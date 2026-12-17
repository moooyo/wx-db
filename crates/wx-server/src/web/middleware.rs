use super::*;

fn static_decompressed_cache() -> &'static RwLock<HashMap<String, Bytes>> {
    static CACHE: OnceLock<RwLock<HashMap<String, Bytes>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn normalize_etag(tag: &str) -> &str {
    let trimmed = tag.trim();
    trimmed
        .strip_prefix("W/")
        .or_else(|| trimmed.strip_prefix("w/"))
        .unwrap_or(trimmed)
        .trim()
}

pub(super) fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let Some(raw) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed == "*" {
        return true;
    }
    let target = normalize_etag(etag);
    trimmed
        .split(',')
        .any(|candidate| normalize_etag(candidate) == target)
}

fn accepted_encodings(headers: &HeaderMap) -> (bool, bool) {
    let Some(raw) = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
    else {
        return (false, false);
    };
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

fn serve_embedded_asset(
    key: &str,
    asset: embedded_assets::EmbeddedAsset,
    headers: &HeaderMap,
    cache_control: Option<&'static str>,
) -> Response {
    let has_compressed = asset.zst.is_some() || asset.gz.is_some();

    if if_none_match_matches(headers, asset.etag) {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        let h = resp.headers_mut();
        h.insert(header::ETAG, HeaderValue::from_static(asset.etag));
        if has_compressed {
            append_vary_accept_encoding(h);
        }
        if let Some(cc) = cache_control {
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
        }
        return resp;
    }

    let (accepts_zstd, accepts_gzip) = accepted_encodings(headers);

    let mut resp = match (accepts_zstd, accepts_gzip, asset.zst, asset.gz, asset.raw) {
        (true, _, Some(bytes), _, _) => {
            let mut r = (StatusCode::OK, bytes).into_response();
            let h = r.headers_mut();
            h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("zstd"));
            h.insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
            r
        }
        (_, true, _, Some(bytes), _) => {
            let mut r = (StatusCode::OK, bytes).into_response();
            let h = r.headers_mut();
            h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            h.insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
            r
        }
        (_, _, _, _, Some(raw)) => {
            let mut r = (StatusCode::OK, raw).into_response();
            r.headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from(raw.len()));
            r
        }
        (_, _, Some(zst), _, None) => {
            let cached = static_decompressed_cache()
                .read()
                .expect("static_decompressed_cache read")
                .get(key)
                .cloned();
            let plain = match cached {
                Some(c) => c,
                None => {
                    let decoded = zstd::stream::decode_all(zst).unwrap_or_default();
                    let b = Bytes::from(decoded);
                    static_decompressed_cache()
                        .write()
                        .expect("static_decompressed_cache write")
                        .insert(key.to_string(), b.clone());
                    b
                }
            };
            let len = plain.len();
            let mut r = (StatusCode::OK, plain).into_response();
            r.headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from(len));
            r
        }
        _ => (StatusCode::OK, Bytes::new()).into_response(),
    };

    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(asset.mime));
    h.insert(header::ETAG, HeaderValue::from_static(asset.etag));
    if has_compressed {
        append_vary_accept_encoding(h);
    }
    if let Some(cc) = cache_control {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
    }
    resp
}

fn serve_embedded_response(
    key: &str,
    headers: &HeaderMap,
    cache_control: Option<&'static str>,
) -> Option<Response> {
    let asset = embedded_assets::get_embedded_asset(key)?;
    Some(serve_embedded_asset(key, asset, headers, cache_control))
}

pub(super) async fn serve_index(headers: HeaderMap) -> Response {
    serve_embedded_response("/index.html", &headers, Some("no-cache"))
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "UI index missing").into_response())
}

pub(super) async fn serve_ui_asset(
    AxumPath(path): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let key = format!("/ui/{}", path.trim_start_matches('/'));
    serve_embedded_response(
        &key,
        &headers,
        Some("public, max-age=31536000, immutable"),
    )
    .unwrap_or_else(|| (StatusCode::NOT_FOUND, "asset not found").into_response())
}

pub(super) async fn spa_fallback(req: Request) -> Response {
    let path = req.uri().path();
    if path.starts_with("/api/") || path.starts_with("/blob/") || path.starts_with("/ui/") {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    // Check if an exact static asset exists at root (e.g. favicon), otherwise serve SPA index.html.
    if let Some(resp) = serve_embedded_response(path, req.headers(), None) {
        return resp;
    }
    serve_embedded_response("/index.html", req.headers(), Some("no-cache"))
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "UI index missing").into_response())
}

pub(super) fn static_compressed_cache() -> &'static RwLock<HashMap<(String, &'static str), Bytes>> {
    static CACHE: OnceLock<RwLock<HashMap<(String, &'static str), Bytes>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

pub(super) fn compress_bytes(bytes: &[u8], encoding: &'static str) -> Option<Vec<u8>> {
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
    let static_cache_path = path.starts_with("/ui/").then(|| path.to_string());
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

    let static_cache_key = static_cache_path.map(|p| (p, encoding));
    if let Some(ref key) = static_cache_key {
        if let Some(cached) = static_compressed_cache()
            .read()
            .expect("static_compressed_cache read")
            .get(key)
            .cloned()
        {
            let (mut parts, _body) = resp.into_parts();
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
            parts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from(cached.len()));
            append_vary_accept_encoding(&mut parts.headers);
            return Response::from_parts(parts, Body::from(cached));
        }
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
            Err(_) => {
                let prefix = futures_util::stream::iter(
                    chunks.into_iter().map(Ok::<Bytes, axum::Error>),
                );
                return Response::from_parts(parts, Body::from_stream(prefix.chain(stream)));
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
            if let Some(key) = static_cache_key {
                let mut guard = static_compressed_cache()
                    .write()
                    .expect("static_compressed_cache write");
                if guard.len() >= STATIC_COMPRESS_CACHE_CAP && !guard.contains_key(&key) {
                    guard.clear();
                }
                guard.insert(key, out.clone());
            }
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

pub(super) fn pick_encoding(accept_encoding: &str) -> Option<&'static str> {
    let mut has_zstd = false;
    let mut has_gzip = false;
    for item in accept_encoding.split(',') {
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

pub(super) fn slow_http_threshold_ms() -> u64 {
    static THRESHOLD: OnceLock<u64> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("WX_DB_SLOW_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_SLOW_HTTP_MS)
    })
}

pub(super) fn sanitize_uri_for_log(uri: &axum::http::Uri) -> String {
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


/// Fixed-length constant-time comparison via SHA-256 digests so token length is not leaked by timing.
pub(super) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let da = Sha256::digest(a);
    let db = Sha256::digest(b);
    let mut diff = 0u8;
    for (&x, &y) in da.iter().zip(db.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(super) fn is_https_request(headers: &HeaderMap) -> bool {
    if headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .next()
                .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
        })
    {
        return true;
    }
    headers
        .get(header::FORWARDED)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.to_ascii_lowercase()
                .split(';')
                .any(|part| part.trim() == "proto=https")
        })
}

pub(super) fn extract_request_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth.trim();
        if let Some(tok) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let tok = tok.trim();
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    if let Some(tok) = headers.get("x-api-token").and_then(|v| v.to_str().ok()) {
        let tok = tok.trim();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == "wx_db_token" {
                    let v = v.trim();
                    if !v.is_empty() {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

pub(super) fn extract_sync_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth.trim();
        if let Some(tok) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let tok = tok.trim();
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    if let Some(tok) = headers.get("x-sync-token").and_then(|v| v.to_str().ok()) {
        let tok = tok.trim();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    None
}

pub(super) async fn auth_middleware(State(st): State<Arc<WebState>>, req: Request, next: Next) -> Response {
    if st.no_auth {
        return next.run(req).await;
    }
    let path = req.uri().path();

    // Least-privilege isolation: `/api/sync/*` ONLY accepts `WX_DB_SYNC_TOKEN` (never browser
    // cookies or `WX_DB_API_TOKEN`), and fails closed with 503 if `WX_DB_SYNC_TOKEN` is unset.
    if path.starts_with("/api/sync/") {
        let Some(expected_sync) = st.sync_token.as_deref() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "sync API disabled: set WX_DB_SYNC_TOKEN",
            )
                .into_response();
        };
        if let Some(provided) = extract_sync_token(req.headers()) {
            if constant_time_eq(expected_sync.as_bytes(), provided.as_bytes()) {
                return next.run(req).await;
            }
        }
        return (
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"wx-db-sync\""),
            )],
            "unauthorized",
        )
            .into_response();
    }

    let Some(expected) = st.api_token.as_deref() else {
        return next.run(req).await;
    };
    let is_protected = path.starts_with("/api/") || path.starts_with("/blob/");
    if !is_protected
        || path == "/api/auth/status"
        || path == "/api/auth/login"
        || path == "/api/auth/logout"
    {
        return next.run(req).await;
    }
    if let Some(provided) = extract_request_token(req.headers()) {
        if constant_time_eq(expected.as_bytes(), provided.as_bytes()) {
            return next.run(req).await;
        }
    }
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"wx-db\""),
        )],
        "unauthorized",
    )
        .into_response()
}

pub(super) async fn api_auth_status(State(st): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    let Some(expected) = st.api_token.as_deref() else {
        return Json(serde_json::json!({ "authenticated": true, "auth_enabled": false }))
            .into_response();
    };
    let authenticated = extract_request_token(&headers)
        .is_some_and(|provided| constant_time_eq(expected.as_bytes(), provided.as_bytes()));
    Json(serde_json::json!({
        "authenticated": authenticated,
        "auth_enabled": true,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub(super) struct LoginBody {
    pub(super) token: String,
}

pub(super) async fn api_auth_login(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let Some(expected) = st.api_token.as_deref() else {
        return Json(serde_json::json!({ "ok": true, "auth_enabled": false })).into_response();
    };
    let now = Instant::now();
    {
        let mut fails = st.login_failures.lock().expect("login_failures lock");
        while fails
            .front()
            .is_some_and(|t| now.duration_since(*t) > LOGIN_RATE_WINDOW)
        {
            fails.pop_front();
        }
        if fails.len() >= LOGIN_MAX_FAILURES {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, HeaderValue::from_static("60"))],
                "too many failed login attempts",
            )
                .into_response();
        }
    }
    if !constant_time_eq(expected.as_bytes(), body.token.trim().as_bytes()) {
        let mut fails = st.login_failures.lock().expect("login_failures lock");
        fails.push_back(now);
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    st.login_failures
        .lock()
        .expect("login_failures lock")
        .clear();

    let secure_attr = if is_https_request(&headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "wx_db_token={expected}; Path=/; HttpOnly; SameSite=Strict{secure_attr}; Max-Age=2592000"
    );
    let mut resp = Json(serde_json::json!({ "ok": true, "auth_enabled": true })).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

pub(super) async fn api_auth_logout(headers: HeaderMap) -> Response {
    let secure_attr = if is_https_request(&headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!("wx_db_token=; Path=/; HttpOnly; SameSite=Strict{secure_attr}; Max-Age=0");
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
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

    #[tokio::test]
    async fn embedded_asset_precompression_and_etag_304() {
        use super::{embedded_assets::EmbeddedAsset, if_none_match_matches, serve_embedded_asset};
        use axum::{
            body::to_bytes,
            http::{header, HeaderMap, HeaderValue, StatusCode},
        };
        use flate2::{read::GzDecoder, write::GzEncoder, Compression};
        use std::io::{Read, Write};

        let plain_bytes: Vec<u8> = b"console.log('wx-db embedded asset test payload');\n".repeat(40);
        let zst_bytes: &'static [u8] =
            Box::leak(zstd::bulk::compress(&plain_bytes, 11).unwrap().into_boxed_slice());
        let gz_bytes: &'static [u8] = {
            let mut enc = GzEncoder::new(Vec::new(), Compression::best());
            enc.write_all(&plain_bytes).unwrap();
            Box::leak(enc.finish().unwrap().into_boxed_slice())
        };

        let asset = EmbeddedAsset {
            mime: "application/javascript; charset=utf-8",
            etag: "\"0123456789abcdef\"",
            zst: Some(zst_bytes),
            gz: Some(gz_bytes),
            raw: None,
        };

        // 1. If-None-Match matching variants -> 304 Not Modified with empty body
        for inm in [
            "\"0123456789abcdef\"",
            "W/\"0123456789abcdef\"",
            "\"aaaa\", \"0123456789abcdef\", \"bbbb\"",
            "*",
        ] {
            let mut hdrs = HeaderMap::new();
            hdrs.insert(header::IF_NONE_MATCH, HeaderValue::from_str(inm).unwrap());
            assert!(if_none_match_matches(&hdrs, asset.etag), "should match {inm}");
            let resp = serve_embedded_asset(
                "/test/app.js",
                asset,
                &hdrs,
                Some("public, max-age=31536000, immutable"),
            );
            assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(
                resp.headers().get(header::ETAG).unwrap(),
                "\"0123456789abcdef\""
            );
            assert_eq!(
                resp.headers().get(header::CACHE_CONTROL).unwrap(),
                "public, max-age=31536000, immutable"
            );
            let body = to_bytes(resp.into_body(), 1024).await.unwrap();
            assert!(body.is_empty());
        }

        // Non-matching If-None-Match returns 200
        {
            let mut hdrs = HeaderMap::new();
            hdrs.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"deadbeef\""));
            assert!(!if_none_match_matches(&hdrs, asset.etag));
        }

        // 2. Accept-Encoding: zstd, gzip -> serves precompressed zstd directly
        {
            let mut hdrs = HeaderMap::new();
            hdrs.insert(
                header::ACCEPT_ENCODING,
                HeaderValue::from_static("gzip, zstd"),
            );
            let resp = serve_embedded_asset("/test/app.js", asset, &hdrs, Some("no-cache"));
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(resp.headers().get(header::CONTENT_ENCODING).unwrap(), "zstd");
            assert_eq!(
                resp.headers().get(header::ETAG).unwrap(),
                "\"0123456789abcdef\""
            );
            assert!(resp
                .headers()
                .get(header::VARY)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Accept-Encoding"));
            let body = to_bytes(resp.into_body(), 1024 * 64).await.unwrap();
            assert_eq!(body.as_ref(), zst_bytes);
            assert_eq!(zstd::stream::decode_all(body.as_ref()).unwrap(), plain_bytes);
        }

        // 3. Accept-Encoding: gzip (and zstd;q=0, gzip) -> serves precompressed gzip directly
        for ae in ["gzip", "zstd;q=0, gzip"] {
            let mut hdrs = HeaderMap::new();
            hdrs.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(ae));
            let resp = serve_embedded_asset("/test/app.js", asset, &hdrs, None);
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(resp.headers().get(header::CONTENT_ENCODING).unwrap(), "gzip");
            assert_eq!(
                resp.headers().get(header::ETAG).unwrap(),
                "\"0123456789abcdef\""
            );
            let body = to_bytes(resp.into_body(), 1024 * 64).await.unwrap();
            assert_eq!(body.as_ref(), gz_bytes);
            let mut dec = GzDecoder::new(body.as_ref());
            let mut decoded = Vec::new();
            dec.read_to_end(&mut decoded).unwrap();
            assert_eq!(decoded, plain_bytes);
        }

        // 4. Identity fallback (no Accept-Encoding) -> lazily decodes zstd to plain bytes
        {
            let hdrs = HeaderMap::new();
            let resp = serve_embedded_asset("/test/app.js", asset, &hdrs, None);
            assert_eq!(resp.status(), StatusCode::OK);
            assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());
            assert_eq!(
                resp.headers().get(header::ETAG).unwrap(),
                "\"0123456789abcdef\""
            );
            let body = to_bytes(resp.into_body(), 1024 * 64).await.unwrap();
            assert_eq!(body.as_ref(), plain_bytes.as_slice());
        }
    }
}
