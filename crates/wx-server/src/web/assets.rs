//! Embedded Vite + Preact UI static asset serving, precompressed content negotiation, and ETag 304.
use super::*;

mod embedded_assets {
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
}

/// Strict zero-CDN Content Security Policy for the self-hosted Vite + Preact SPA.
pub(super) const UI_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'";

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

fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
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
    headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(parse_accepted_encodings)
        .unwrap_or((false, false))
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

#[cfg(test)]
mod tests {
    use super::{embedded_assets::EmbeddedAsset, if_none_match_matches, serve_embedded_asset};

    #[tokio::test]
    async fn embedded_asset_precompression_and_etag_304() {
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
