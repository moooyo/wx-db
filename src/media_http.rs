//! Streaming HTTP Range responses for local owner media viewing.
//!
//! Operates strictly on an already-authorized read-only [`std::fs::File`] without
//! touching filesystem paths. MIME sniffing is restricted to an allowlist of safe
//! raster image, audio, and video formats; everything else is served as an
//! attachment (`application/octet-stream`) with `X-Content-Type-Options: nosniff`.

use std::io::{self, SeekFrom};

use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::Response,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

const SNIFF_LEN: usize = 512;
const STREAM_CHUNK_SIZE: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeOutcome {
    Full,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MediaType {
    content_type: &'static str,
    inline: bool,
}

impl MediaType {
    const fn inline(content_type: &'static str) -> Self {
        Self {
            content_type,
            inline: true,
        }
    }

    const fn attachment() -> Self {
        Self {
            content_type: "application/octet-stream",
            inline: false,
        }
    }

    const fn disposition(self) -> &'static str {
        if self.inline {
            "inline"
        } else {
            "attachment"
        }
    }
}

/// Streams a read-only file as an HTTP response supporting single byte ranges
/// (`200 OK`, `206 Partial Content`, `416 Range Not Satisfiable`) with bounded
/// per-stream memory.
pub async fn stream(file: std::fs::File, headers: HeaderMap) -> Response {
    stream_with_etag(file, headers, None).await
}

/// Streams a read-only content-addressed blob with immutable private caching and
/// optional `ETag` / `If-None-Match` (`304 Not Modified`) handling.
pub async fn stream_with_etag(
    file: std::fs::File,
    headers: HeaderMap,
    etag: Option<&str>,
) -> Response {
    if let Some(tag) = etag {
        if if_none_match_matches(&headers, tag) {
            return not_modified_response(tag);
        }
    }

    let mut file = tokio::fs::File::from_std(file);

    let meta = match file.metadata().await {
        Ok(meta) if meta.is_file() => meta,
        _ => return internal_error(),
    };
    let total_len = meta.len();

    let range = parse_range_header(&headers, total_len);
    if matches!(range, RangeOutcome::Unsatisfiable) {
        return unsatisfiable_response(total_len);
    }

    let mut prefix = [0u8; SNIFF_LEN];
    let (media, sniffed_len) = if total_len == 0 {
        (MediaType::attachment(), 0)
    } else {
        if file.seek(SeekFrom::Start(0)).await.is_err() {
            return internal_error();
        }
        let n = match read_prefix(&mut file, &mut prefix).await {
            Ok(n) => n,
            Err(_) => return internal_error(),
        };
        (sniff_media(&prefix[..n]), n)
    };

    let (status, content_len, content_range) = match range {
        RangeOutcome::Full => (StatusCode::OK, total_len, None),
        RangeOutcome::Partial { start, end } => (
            StatusCode::PARTIAL_CONTENT,
            (end - start) + 1,
            Some(format!("bytes {start}-{end}/{total_len}")),
        ),
        RangeOutcome::Unsatisfiable => unreachable!(),
    };

    let body = if content_len == 0 {
        Body::empty()
    } else {
        match range {
            RangeOutcome::Full => {
                // Reuse the already-read sniff buffer without seeking back to offset 0.
                if total_len <= sniffed_len as u64 {
                    Body::from(prefix[..total_len as usize].to_vec())
                } else {
                    let remaining = total_len - sniffed_len as u64;
                    let chained = AsyncReadExt::chain(
                        io::Cursor::new(prefix[..sniffed_len].to_vec()),
                        file.take(remaining),
                    );
                    Body::from_stream(ReaderStream::with_capacity(chained, STREAM_CHUNK_SIZE))
                }
            }
            RangeOutcome::Partial { start, end } => {
                if end < sniffed_len as u64 {
                    Body::from(prefix[start as usize..=(end as usize)].to_vec())
                } else {
                    if start != sniffed_len as u64
                        && file.seek(SeekFrom::Start(start)).await.is_err()
                    {
                        return internal_error();
                    }
                    let limited = file.take(content_len);
                    Body::from_stream(ReaderStream::with_capacity(limited, STREAM_CHUNK_SIZE))
                }
            }
            RangeOutcome::Unsatisfiable => unreachable!(),
        }
    };

    let mut builder = Response::builder()
        .status(status)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static(media.content_type),
        )
        .header(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static(media.disposition()),
        )
        .header(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        )
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=31536000, immutable"),
        )
        .header(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"))
        .header(header::CONTENT_LENGTH, HeaderValue::from(content_len));

    if let Some(tag) = etag {
        if let Ok(val) = HeaderValue::from_str(tag) {
            builder = builder.header(header::ETAG, val);
        }
    }

    if let Some(cr) = content_range {
        builder = builder.header(header::CONTENT_RANGE, cr);
    }

    builder.body(body).unwrap_or_else(|_| internal_error())
}

pub(crate) fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let Some(raw) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    raw.split(',').any(|part| {
        let p = part.trim();
        p == "*" || p == etag || p.strip_prefix("W/") == Some(etag)
    })
}

pub(crate) fn not_modified_response(etag: &str) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=31536000, immutable"),
        )
        .header(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
    if let Ok(val) = HeaderValue::from_str(etag) {
        builder = builder.header(header::ETAG, val);
    }
    builder.body(Body::empty()).unwrap_or_else(|_| internal_error())
}

fn internal_error() -> Response {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        )
        .body(Body::empty())
        .expect("static 500 response must build")
}

fn unsatisfiable_response(total_len: u64) -> Response {
    Response::builder()
        .status(StatusCode::RANGE_NOT_SATISFIABLE)
        .header(header::CONTENT_RANGE, format!("bytes */{total_len}"))
        .header(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"))
        .header(header::CONTENT_LENGTH, HeaderValue::from(0u64))
        .header(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        )
        .body(Body::empty())
        .unwrap_or_else(|_| internal_error())
}

async fn read_prefix(file: &mut tokio::fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

fn parse_range_header(headers: &HeaderMap, total_len: u64) -> RangeOutcome {
    let mut values = headers.get_all(header::RANGE).iter();
    let Some(first) = values.next() else {
        return RangeOutcome::Full;
    };
    if values.next().is_some() {
        // Multiple Range headers imply multi-range; fall back to full 200 OK.
        return RangeOutcome::Full;
    }

    let Ok(raw) = first.to_str() else {
        return RangeOutcome::Full;
    };
    let Some((unit, spec)) = raw.trim().split_once('=') else {
        return RangeOutcome::Full;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return RangeOutcome::Full;
    }

    let spec = spec.trim();
    if spec.contains(',') {
        // Multi-range requests are not served as multipart/byteranges; fall back to 200 OK.
        return RangeOutcome::Full;
    }

    parse_single_byte_range(spec, total_len)
}

fn parse_single_byte_range(spec: &str, total_len: u64) -> RangeOutcome {
    let Some((start_str, end_str)) = spec.split_once('-') else {
        return RangeOutcome::Unsatisfiable;
    };

    if start_str.is_empty() {
        let Some(suffix_len) = parse_u64_strict(end_str) else {
            return RangeOutcome::Unsatisfiable;
        };
        if suffix_len == 0 || total_len == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        let start = total_len.saturating_sub(suffix_len);
        return RangeOutcome::Partial {
            start,
            end: total_len - 1,
        };
    }

    let Some(start) = parse_u64_strict(start_str) else {
        return RangeOutcome::Unsatisfiable;
    };
    if start >= total_len {
        return RangeOutcome::Unsatisfiable;
    }

    if end_str.is_empty() {
        return RangeOutcome::Partial {
            start,
            end: total_len - 1,
        };
    }

    let Some(raw_end) = parse_u64_strict(end_str) else {
        return RangeOutcome::Unsatisfiable;
    };
    if raw_end < start {
        return RangeOutcome::Unsatisfiable;
    }

    RangeOutcome::Partial {
        start,
        end: raw_end.min(total_len - 1),
    }
}

fn parse_u64_strict(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

/// Unified magic-byte sniffer for common raster image formats plus WeChat WXGF containers.
/// Avoids over-broad `RIFF` matches by verifying the `WEBP` sub-header at bytes `8..12`.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        Some("image/png")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(&[0x49, 0x49, 0x2A, 0x00])
        || bytes.starts_with(&[0x4D, 0x4D, 0x00, 0x2A])
    {
        Some("image/tiff")
    } else if is_bmp(bytes) {
        Some("image/bmp")
    } else if bytes.starts_with(b"wxgf") {
        Some("application/x-wxgf")
    } else {
        None
    }
}

/// Returns `true` when `bytes` starts with a browser-safe raster image signature (PNG, JPEG, WebP, GIF).
pub fn is_valid_raster_image(bytes: &[u8]) -> bool {
    matches!(
        image::guess_format(bytes),
        Ok(image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::WebP
            | image::ImageFormat::Gif)
    )
}

fn sniff_media(bytes: &[u8]) -> MediaType {
    // Raster images (never SVG)
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return MediaType::inline("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return MediaType::inline("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return MediaType::inline("image/gif");
    }
    if is_bmp(bytes) {
        return MediaType::inline("image/bmp");
    }

    // RIFF containers (WebP, WAV, AVI)
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" {
        return match &bytes[8..12] {
            b"WEBP" => MediaType::inline("image/webp"),
            b"WAVE" => MediaType::inline("audio/wav"),
            b"AVI " => MediaType::inline("video/x-msvideo"),
            _ => MediaType::attachment(),
        };
    }

    // ISO Base Media File Format (MP4, M4A, MOV, 3GP, AVIF, HEIC/HEIF)
    if let Some(mime) = sniff_isobmff(bytes) {
        return MediaType::inline(mime);
    }

    // EBML containers (WebM, Matroska)
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        if contains_subslice(bytes, b"webm") {
            return MediaType::inline("video/webm");
        }
        if contains_subslice(bytes, b"matroska") {
            return MediaType::inline("video/x-matroska");
        }
        return MediaType::attachment();
    }

    // Audio formats
    if bytes.starts_with(b"fLaC") {
        return MediaType::inline("audio/flac");
    }
    if bytes.starts_with(b"OggS") {
        if contains_subslice(bytes, b"\x80theora") {
            return MediaType::inline("video/ogg");
        }
        return MediaType::inline("audio/ogg");
    }
    if bytes.starts_with(b"#!AMR\n") {
        return MediaType::inline("audio/amr");
    }
    if bytes.starts_with(b"#!AMR-WB\n") {
        return MediaType::inline("audio/amr-wb");
    }
    if is_id3v2(bytes) {
        return MediaType::inline("audio/mpeg");
    }
    if is_adts_aac(bytes) {
        return MediaType::inline("audio/aac");
    }
    if is_mpeg_audio_frame(bytes) {
        return MediaType::inline("audio/mpeg");
    }

    MediaType::attachment()
}

fn is_bmp(bytes: &[u8]) -> bool {
    if bytes.len() < 18 || &bytes[0..2] != b"BM" || bytes[6..10] != [0, 0, 0, 0] {
        return false;
    }
    let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    matches!(dib_size, 12 | 40 | 52 | 56 | 64 | 108 | 124)
}

fn sniff_isobmff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if box_size != 1 && box_size < 12 {
        return None;
    }

    let major = &bytes[8..12];
    match major {
        b"avif" | b"avis" => Some("image/avif"),
        b"heic" | b"heix" | b"hevc" | b"hevx" => Some("image/heic"),
        b"mif1" | b"msf1" => {
            let end = if box_size == 1 {
                bytes.len()
            } else {
                box_size.min(bytes.len())
            };
            let mut offset = 16;
            while offset + 4 <= end {
                match &bytes[offset..offset + 4] {
                    b"avif" | b"avis" => return Some("image/avif"),
                    b"heic" | b"heix" | b"hevc" | b"hevx" => return Some("image/heic"),
                    _ => {}
                }
                offset += 4;
            }
            Some("image/heif")
        }
        b"M4A " | b"M4B " => Some("audio/mp4"),
        b"qt  " => Some("video/quicktime"),
        b"3gp4" | b"3gp5" | b"3gp6" | b"3gp7" | b"3g2a" | b"3g2b" => Some("video/3gpp"),
        b"isom" | b"iso2" | b"iso3" | b"iso4" | b"iso5" | b"iso6" | b"mp41" | b"mp42" | b"M4V "
        | b"avc1" | b"dash" => Some("video/mp4"),
        _ => None,
    }
}

fn is_id3v2(bytes: &[u8]) -> bool {
    bytes.len() >= 10
        && &bytes[0..3] == b"ID3"
        && bytes[3] < 0xFF
        && bytes[4] < 0xFF
        && (bytes[6] & 0x80) == 0
        && (bytes[7] & 0x80) == 0
        && (bytes[8] & 0x80) == 0
        && (bytes[9] & 0x80) == 0
}

fn is_adts_aac(bytes: &[u8]) -> bool {
    bytes.len() >= 7
        && bytes[0] == 0xFF
        && (bytes[1] & 0xF6) == 0xF0
        && ((bytes[2] >> 2) & 0x0F) < 13
}

fn is_mpeg_audio_frame(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && bytes[0] == 0xFF
        && (bytes[1] & 0xE0) == 0xE0
        && ((bytes[1] >> 3) & 0x03) != 0x01
        && ((bytes[1] >> 1) & 0x03) != 0x00
        && ((bytes[2] >> 4) & 0x0F) != 0x0F
        && ((bytes[2] >> 2) & 0x03) != 0x03
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Write;

    use axum::body::to_bytes;

    fn headers_with_range(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, HeaderValue::from_str(value).unwrap());
        headers
    }

    fn temp_file_with(bytes: &[u8]) -> std::fs::File {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file.flush().unwrap();
        // Deliberately leave cursor at EOF to verify `stream` seeks before sniffing/reading.
        file
    }

    #[test]
    fn range_parsing_rules() {
        assert_eq!(
            parse_range_header(&HeaderMap::new(), 10),
            RangeOutcome::Full
        );
        assert_eq!(
            parse_range_header(&headers_with_range("bytes=0-0"), 10),
            RangeOutcome::Partial { start: 0, end: 0 }
        );
        assert_eq!(
            parse_range_header(&headers_with_range("bytes=2-5"), 10),
            RangeOutcome::Partial { start: 2, end: 5 }
        );
        assert_eq!(
            parse_range_header(&headers_with_range("bytes=5-999"), 10),
            RangeOutcome::Partial { start: 5, end: 9 }
        );
        assert_eq!(
            parse_range_header(&headers_with_range("bytes=7-"), 10),
            RangeOutcome::Partial { start: 7, end: 9 }
        );
        assert_eq!(
            parse_range_header(&headers_with_range("bytes=-4"), 10),
            RangeOutcome::Partial { start: 6, end: 9 }
        );
        assert_eq!(
            parse_range_header(&headers_with_range("bytes=-500"), 10),
            RangeOutcome::Partial { start: 0, end: 9 }
        );
        assert_eq!(
            parse_range_header(&headers_with_range("BYTES=1-3"), 10),
            RangeOutcome::Partial { start: 1, end: 3 }
        );

        // Unsatisfiable and malformed byte ranges
        for bad in [
            "bytes=10-",
            "bytes=10-20",
            "bytes=5-2",
            "bytes=-0",
            "bytes=-",
            "bytes=",
            "bytes=abc",
            "bytes=+1-2",
            "bytes=1-+2",
            "bytes=0-1-2",
        ] {
            assert_eq!(
                parse_range_header(&headers_with_range(bad), 10),
                RangeOutcome::Unsatisfiable,
                "expected unsatisfiable for {bad}"
            );
        }

        // Empty file rejects all byte ranges
        for empty_bad in ["bytes=0-0", "bytes=0-", "bytes=-1", "bytes=-0"] {
            assert_eq!(
                parse_range_header(&headers_with_range(empty_bad), 0),
                RangeOutcome::Unsatisfiable,
                "expected unsatisfiable on empty file for {empty_bad}"
            );
        }

        // Unknown range unit and multi-range fall back to full 200 OK
        assert_eq!(
            parse_range_header(&headers_with_range("items=0-5"), 10),
            RangeOutcome::Full
        );
        assert_eq!(
            parse_range_header(&headers_with_range("bytes=0-1, 4-5"), 10),
            RangeOutcome::Full
        );
        let mut multi_headers = HeaderMap::new();
        multi_headers.append(header::RANGE, HeaderValue::from_static("bytes=0-1"));
        multi_headers.append(header::RANGE, HeaderValue::from_static("bytes=4-5"));
        assert_eq!(parse_range_header(&multi_headers, 10), RangeOutcome::Full);
    }

    #[test]
    fn mime_sniffing_allowlist_and_safety() {
        assert_eq!(
            sniff_media(b"\x89PNG\r\n\x1a\nrest"),
            MediaType::inline("image/png")
        );
        assert_eq!(
            sniff_media(&[0xFF, 0xD8, 0xFF, 0xE0]),
            MediaType::inline("image/jpeg")
        );
        assert_eq!(sniff_media(b"GIF89a..."), MediaType::inline("image/gif"));
        assert_eq!(
            sniff_media(b"RIFF\x24\x00\x00\x00WEBP"),
            MediaType::inline("image/webp")
        );
        assert_eq!(
            sniff_media(b"RIFF\x24\x00\x00\x00WAVE"),
            MediaType::inline("audio/wav")
        );
        assert_eq!(
            sniff_media(b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isommp42"),
            MediaType::inline("video/mp4")
        );
        assert_eq!(
            sniff_media(b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00M4A "),
            MediaType::inline("audio/mp4")
        );
        assert_eq!(
            sniff_media(b"\x00\x00\x00\x18ftypmif1\x00\x00\x00\x00mif1avif"),
            MediaType::inline("image/avif")
        );
        assert_eq!(
            sniff_media(b"\x1A\x45\xDF\xA3\x93\x42\x82\x84webm"),
            MediaType::inline("video/webm")
        );
        assert_eq!(
            sniff_media(b"fLaC\x00\x00\x00\x22"),
            MediaType::inline("audio/flac")
        );
        assert_eq!(sniff_media(b"OggS\x00\x02"), MediaType::inline("audio/ogg"));
        assert_eq!(
            sniff_media(b"ID3\x03\x00\x00\x00\x00\x00\x00"),
            MediaType::inline("audio/mpeg")
        );
        assert_eq!(
            sniff_media(&[0xFF, 0xFB, 0x90, 0x00]),
            MediaType::inline("audio/mpeg")
        );
        assert_eq!(
            sniff_media(&[0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F, 0xFC]),
            MediaType::inline("audio/aac")
        );
        assert_eq!(sniff_media(b"#!AMR\nrest"), MediaType::inline("audio/amr"));

        // HTML, SVG, XML, text, and unknown binary must never be served inline
        for unsafe_payload in [
            b"<!DOCTYPE html><html><script>alert(1)</script></html>".as_slice(),
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>".as_slice(),
            b"<?xml version=\"1.0\"?><svg></svg>".as_slice(),
            b"BM plain text not a bmp".as_slice(),
            b"plain text file".as_slice(),
            b"".as_slice(),
        ] {
            let mt = sniff_media(unsafe_payload);
            assert_eq!(mt, MediaType::attachment());
            assert_eq!(mt.disposition(), "attachment");
        }
    }

    #[tokio::test]
    async fn full_200_response_known_media() {
        let mut payload = b"\x89PNG\r\n\x1a\n".to_vec();
        payload.extend_from_slice(b"0123456789abcdef");

        let resp = stream(temp_file_with(&payload), HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(resp.headers()[header::CONTENT_DISPOSITION], "inline");
        assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(resp.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(
            resp.headers()[header::CONTENT_LENGTH],
            payload.len().to_string().as_str()
        );
        assert!(resp.headers().get(header::CONTENT_RANGE).is_none());

        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), payload.as_slice());
    }

    #[tokio::test]
    async fn partial_206_closed_open_and_suffix_ranges() {
        let mut payload = b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec();
        payload.extend_from_slice(b"ABCDEFGHIJ"); // total 20 bytes

        // Closed range
        let resp = stream(temp_file_with(&payload), headers_with_range("bytes=10-14")).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "audio/mpeg");
        assert_eq!(resp.headers()[header::CONTENT_DISPOSITION], "inline");
        assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes 10-14/20");
        assert_eq!(resp.headers()[header::CONTENT_LENGTH], "5");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), b"ABCDE");

        // Open-ended range
        let resp = stream(temp_file_with(&payload), headers_with_range("bytes=15-")).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes 15-19/20");
        assert_eq!(resp.headers()[header::CONTENT_LENGTH], "5");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), b"FGHIJ");

        // Suffix range
        let resp = stream(temp_file_with(&payload), headers_with_range("bytes=-4")).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes 16-19/20");
        assert_eq!(resp.headers()[header::CONTENT_LENGTH], "4");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), b"GHIJ");

        // Oversized suffix clamps to entire file
        let resp = stream(temp_file_with(&payload), headers_with_range("bytes=-999")).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes 0-19/20");
        assert_eq!(resp.headers()[header::CONTENT_LENGTH], "20");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), payload.as_slice());
    }

    #[tokio::test]
    async fn unsatisfiable_416_and_empty_file() {
        let payload = b"\x89PNG\r\n\x1a\n1234";
        let resp = stream(temp_file_with(payload), headers_with_range("bytes=99-120")).await;
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes */12");
        assert_eq!(resp.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(resp.headers()[header::CONTENT_LENGTH], "0");
        assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert!(body.is_empty());

        // Empty file: 200 without Range, 416 with Range
        let resp = stream(temp_file_with(b""), HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(resp.headers()[header::CONTENT_DISPOSITION], "attachment");
        assert_eq!(resp.headers()[header::CONTENT_LENGTH], "0");
        assert!(to_bytes(resp.into_body(), 1024).await.unwrap().is_empty());

        let resp = stream(temp_file_with(b""), headers_with_range("bytes=0-0")).await;
        assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes */0");
    }

    #[tokio::test]
    async fn html_and_svg_served_as_attachment_only() {
        for payload in [
            b"<html><body><script>alert(1)</script></body></html>".as_slice(),
            b"<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"alert(1)\"></svg>".as_slice(),
        ] {
            let resp = stream(temp_file_with(payload), HeaderMap::new()).await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers()[header::CONTENT_TYPE],
                "application/octet-stream"
            );
            assert_eq!(resp.headers()[header::CONTENT_DISPOSITION], "attachment");
            assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            let body = to_bytes(resp.into_body(), 1024).await.unwrap();
            assert_eq!(body.as_ref(), payload);
        }
    }

    #[tokio::test]
    async fn multi_chunk_range_streams_exact_slice() {
        // Larger than 2 * STREAM_CHUNK_SIZE to exercise multi-chunk ReaderStream delivery.
        let total = STREAM_CHUNK_SIZE * 3 + 123;
        let mut payload = vec![0u8; total];
        payload[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        for (i, byte) in payload.iter_mut().enumerate().skip(8) {
            *byte = (i % 251) as u8;
        }

        let start = STREAM_CHUNK_SIZE - 17;
        let end = STREAM_CHUNK_SIZE * 2 + 29;
        let range = format!("bytes={start}-{end}");
        let resp = stream(temp_file_with(&payload), headers_with_range(&range)).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(
            resp.headers()[header::CONTENT_RANGE],
            format!("bytes {start}-{end}/{total}").as_str()
        );
        let expected = &payload[start..=end];
        assert_eq!(
            resp.headers()[header::CONTENT_LENGTH],
            expected.len().to_string().as_str()
        );

        let body = to_bytes(resp.into_body(), total).await.unwrap();
        assert_eq!(body.as_ref(), expected);
    }

    #[tokio::test]
    async fn full_200_multi_chunk_reuses_sniff_prefix_without_corruption() {
        let total = STREAM_CHUNK_SIZE * 2 + 321;
        let mut payload = vec![0u8; total];
        payload[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        for (i, byte) in payload.iter_mut().enumerate().skip(8) {
            *byte = ((i * 13) % 251) as u8;
        }

        let resp = stream(temp_file_with(&payload), HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(
            resp.headers()[header::CONTENT_LENGTH],
            total.to_string().as_str()
        );
        let body = to_bytes(resp.into_body(), total).await.unwrap();
        assert_eq!(body.as_ref(), payload.as_slice());
    }
}
