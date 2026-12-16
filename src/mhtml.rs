//! A bounded, offline Chromium-style multipart/related subset. Part locations
//! are only evidence: no file resolution, HTTP, script execution or MIME recursion.
use std::collections::HashMap;

use anyhow::{anyhow, bail, ensure, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;

pub const MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;
use crate::article::MAX_INPUT_BYTES as MAX_HTML_BYTES;
const MAX_PART_BYTES: usize = 32 * 1024 * 1024;
const MAX_PARTS: usize = 512;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADER_FIELDS: usize = 128;
const MAX_BOUNDARY_LEN: usize = 70;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub html: Vec<u8>,
    pub location: String,
    pub parts: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub location: Option<String>,
    pub mime: String,
    pub bytes: Vec<u8>,
}

struct ContentType {
    mime: String,
    params: HashMap<String, String>,
}

struct TopLevelMeta<'a> {
    headers: HashMap<String, String>,
    boundary: String,
    expected_start: Option<String>,
    body: &'a [u8],
}

fn parse_top_level(raw: &[u8]) -> Result<TopLevelMeta<'_>> {
    ensure!(!raw.is_empty(), "MHTML input is empty");
    ensure!(
        raw.len() <= MAX_INPUT_BYTES,
        "MHTML input exceeds {MAX_INPUT_BYTES} byte limit"
    );

    let (header_bytes, body) = split_header_and_body(raw)?;
    let headers = parse_headers(header_bytes)?;
    if let Some(version) = headers.get("mime-version") {
        validate_mime_version(version)?;
    }
    if let Some(cte) = headers.get("content-transfer-encoding") {
        let lower = cte.trim().to_ascii_lowercase();
        ensure!(
            matches!(lower.as_str(), "7bit" | "8bit"),
            "unsupported top-level Content-Transfer-Encoding: {cte}"
        );
    }

    let ct_raw = headers
        .get("content-type")
        .ok_or_else(|| anyhow!("missing top-level Content-Type header"))?;
    let ct = parse_content_type(ct_raw)?;
    ensure!(
        ct.mime == "multipart/related",
        "expected multipart/related Content-Type, got {}",
        ct.mime
    );

    let root_type = ct
        .params
        .get("type")
        .ok_or_else(|| anyhow!("missing multipart/related type parameter"))?;
    ensure!(
        root_type.eq_ignore_ascii_case("text/html"),
        "unsupported multipart/related type parameter: {root_type}"
    );

    let boundary = ct
        .params
        .get("boundary")
        .ok_or_else(|| anyhow!("missing multipart/related boundary parameter"))?
        .clone();
    validate_boundary(&boundary)?;

    let expected_start = match ct.params.get("start") {
        Some(start) => Some(normalize_content_id(start)?),
        None => None,
    };

    Ok(TopLevelMeta {
        headers,
        boundary,
        expected_start,
        body,
    })
}

fn parse_root_html_part(
    part_raw: &[u8],
    top_headers: &HashMap<String, String>,
    expected_start: Option<&str>,
) -> Result<(Vec<u8>, String)> {
    let (part_hdr_bytes, part_body) = split_header_and_body(part_raw)?;
    let part_hdrs = parse_headers(part_hdr_bytes)?;
    let part_ct_raw = part_hdrs
        .get("content-type")
        .ok_or_else(|| anyhow!("part 0 missing Content-Type header"))?;
    let part_ct = parse_content_type(part_ct_raw)?;

    ensure!(
        !part_ct.mime.starts_with("multipart/") && !part_ct.mime.starts_with("message/"),
        "nested MIME part is not allowed: {}",
        part_ct.mime
    );

    let location = match part_hdrs.get("content-location") {
        Some(loc) => {
            let trimmed = loc.trim();
            ensure!(!trimmed.is_empty(), "part 0 has empty Content-Location");
            Some(trimmed.to_owned())
        }
        None => None,
    };

    let encoding = part_hdrs
        .get("content-transfer-encoding")
        .map(|s| s.trim())
        .unwrap_or("7bit");
    ensure!(
        !encoding.is_empty(),
        "part 0 has empty Content-Transfer-Encoding"
    );

    if let Some(start_cid) = expected_start {
        let part_cid = part_hdrs
            .get("content-id")
            .ok_or_else(|| anyhow!("conflicting start parameter: first part has no Content-ID"))?;
        ensure!(
            normalize_content_id(part_cid)? == start_cid,
            "conflicting start parameter: does not match first part Content-ID"
        );
    }
    ensure!(
        part_ct.mime == "text/html",
        "first part must be text/html, got {}",
        part_ct.mime
    );
    if let Some(charset) = part_ct.params.get("charset") {
        ensure!(
            charset.eq_ignore_ascii_case("utf-8"),
            "first HTML part must use UTF-8 charset, got {charset}"
        );
    }
    let root_location =
        location.ok_or_else(|| anyhow!("first HTML part missing Content-Location header"))?;
    if let Some(snapshot) = top_headers.get("snapshot-content-location") {
        ensure!(
            snapshot == &root_location,
            "conflicting HTML snapshot location"
        );
    }
    let html = decode_body(part_body, encoding, MAX_HTML_BYTES)?;
    std::str::from_utf8(&html).map_err(|_| anyhow!("first HTML part is not valid UTF-8"))?;
    Ok((html, root_location))
}

/// Fast path for offline rendering: immediately rejects plain HTML and for valid MHTML decodes
/// only the root `text/html` part without splitting or base64-decoding any resource parts.
pub fn parse_html_only(raw: &[u8]) -> Result<Vec<u8>> {
    ensure!(!raw.is_empty(), "MHTML input is empty");
    let mut trimmed = raw;
    if let Some(rest) = trimmed.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        trimmed = rest;
    }
    while let Some((&b, rest)) = trimmed.split_first() {
        if b.is_ascii_whitespace() {
            trimmed = rest;
        } else {
            break;
        }
    }
    if trimmed.starts_with(b"<") {
        bail!("input appears to be plain HTML, not MHTML");
    }

    let top = parse_top_level(raw)?;
    let first_part = extract_first_multipart(top.body, &top.boundary)?;
    let (html, _) =
        parse_root_html_part(first_part, &top.headers, top.expected_start.as_deref())?;
    Ok(html)
}

pub fn parse(raw: &[u8]) -> Result<Package> {
    let top = parse_top_level(raw)?;
    let raw_parts = split_multipart(top.body, &top.boundary)?;
    ensure!(!raw_parts.is_empty(), "MHTML contains no parts");

    let mut iter = raw_parts.into_iter().enumerate();
    let (_, first_raw) = iter.next().expect("non-empty parts");
    let (html, root_location) =
        parse_root_html_part(first_raw, &top.headers, top.expected_start.as_deref())?;

    let mut parts = Vec::with_capacity(iter.len());
    for (idx, part_raw) in iter {
        let (part_hdr_bytes, part_body) = split_header_and_body(part_raw)?;
        let part_hdrs = parse_headers(part_hdr_bytes)?;
        let part_ct_raw = part_hdrs
            .get("content-type")
            .ok_or_else(|| anyhow!("part {idx} missing Content-Type header"))?;
        let part_ct = parse_content_type(part_ct_raw)?;

        ensure!(
            !part_ct.mime.starts_with("multipart/") && !part_ct.mime.starts_with("message/"),
            "nested MIME part is not allowed: {}",
            part_ct.mime
        );

        let location = match part_hdrs.get("content-location") {
            Some(loc) => {
                let trimmed = loc.trim();
                ensure!(!trimmed.is_empty(), "part {idx} has empty Content-Location");
                Some(trimmed.to_owned())
            }
            None => None,
        };

        let encoding = part_hdrs
            .get("content-transfer-encoding")
            .map(|s| s.trim())
            .unwrap_or("7bit");
        ensure!(
            !encoding.is_empty(),
            "part {idx} has empty Content-Transfer-Encoding"
        );

        ensure!(
            part_ct.mime != "text/html" && part_ct.mime != "application/xhtml+xml",
            "multiple HTML parts are not allowed (part {idx})"
        );
        if let (Some(ref start_cid), Some(part_cid)) =
            (&top.expected_start, part_hdrs.get("content-id"))
        {
            ensure!(
                &normalize_content_id(part_cid)? != start_cid,
                "conflicting start parameter: duplicate Content-ID in part {idx}"
            );
        }
        let bytes = decode_body(part_body, encoding, MAX_PART_BYTES)?;
        parts.push(Part {
            location,
            mime: part_ct.mime,
            bytes,
        });
    }

    Ok(Package {
        html,
        location: root_location,
        parts,
    })
}

fn split_header_and_body(raw: &[u8]) -> Result<(&[u8], &[u8])> {
    let mut pos = 0;
    while pos < raw.len() {
        let (line, eol, next) = next_line(raw, pos)?;
        ensure!(!eol.is_empty(), "unterminated header block");
        if line.is_empty() {
            ensure!(pos > 0, "empty header block");
            ensure!(
                pos <= MAX_HEADER_BYTES,
                "MIME header block exceeds {MAX_HEADER_BYTES} byte limit"
            );
            return Ok((&raw[..pos], &raw[next..]));
        }
        ensure!(
            next <= MAX_HEADER_BYTES,
            "MIME header block exceeds {MAX_HEADER_BYTES} byte limit"
        );
        pos = next;
    }
    bail!("missing blank line after headers");
}

fn parse_headers(raw: &[u8]) -> Result<HashMap<String, String>> {
    ensure!(
        raw.len() <= MAX_HEADER_BYTES,
        "MIME header block exceeds {MAX_HEADER_BYTES} byte limit"
    );
    let mut unfolded: Vec<(String, String)> = Vec::new();
    let mut pos = 0;

    while pos < raw.len() {
        let (line, eol, next) = next_line(raw, pos)?;
        ensure!(!eol.is_empty(), "unterminated header line");
        pos = next;

        let line_str =
            std::str::from_utf8(line).map_err(|_| anyhow!("header contains invalid UTF-8"))?;
        ensure!(
            !line_str
                .bytes()
                .any(|b| (b < 0x20 && b != b'\t') || b == 0x7F),
            "header contains control characters"
        );

        if line_str.starts_with(' ') || line_str.starts_with('\t') {
            let (_, val) = unfolded
                .last_mut()
                .ok_or_else(|| anyhow!("header continuation without preceding header"))?;
            let cont = line_str.trim_matches([' ', '\t']);
            if !cont.is_empty() {
                if !val.is_empty() {
                    val.push(' ');
                }
                val.push_str(cont);
            }
            continue;
        }

        ensure!(
            unfolded.len() < MAX_HEADER_FIELDS,
            "MIME header block exceeds {MAX_HEADER_FIELDS} field limit"
        );

        let (name_raw, val_raw) = line_str
            .split_once(':')
            .ok_or_else(|| anyhow!("malformed header line without colon"))?;
        ensure!(
            !name_raw.is_empty()
                && name_raw
                    .bytes()
                    .all(|b| (0x21..=0x7E).contains(&b) && b != b':'),
            "invalid header name: {name_raw}"
        );
        unfolded.push((
            name_raw.to_ascii_lowercase(),
            val_raw.trim_matches([' ', '\t']).to_owned(),
        ));
    }

    let mut map = HashMap::new();
    for (name, val) in unfolded {
        ensure!(
            name != "content-base",
            "Content-Base header override is not allowed"
        );
        let single_valued = name.starts_with("content-")
            || name == "mime-version"
            || name == "snapshot-content-location";
        if let Some(_prev) = map.insert(name.clone(), val) {
            ensure!(!single_valued, "duplicate {name} header");
        }
    }
    Ok(map)
}

fn validate_mime_version(value: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed == "1.0" {
        return Ok(());
    }
    if let Some(rest) = trimmed.strip_prefix("1.0") {
        let rest = rest.trim();
        if rest.starts_with('(') && rest.ends_with(')') {
            return Ok(());
        }
    }
    bail!("unsupported MIME-Version: {value}");
}

fn parse_content_type(value: &str) -> Result<ContentType> {
    let mut parts = value.splitn(2, ';');
    let mime_raw = parts.next().unwrap_or("").trim_matches([' ', '\t']);
    let (ty, sub) = mime_raw
        .split_once('/')
        .ok_or_else(|| anyhow!("invalid Content-Type media type: {mime_raw}"))?;
    ensure!(
        is_mime_token(ty) && is_mime_token(sub),
        "invalid Content-Type media type: {mime_raw}"
    );
    let mime = format!("{}/{}", ty.to_ascii_lowercase(), sub.to_ascii_lowercase());

    let mut params = HashMap::new();
    let mut rest = parts.next().unwrap_or("");
    if value.contains(';') {
        loop {
            rest = rest.trim_start_matches([' ', '\t']);
            ensure!(!rest.is_empty(), "empty parameter in Content-Type");

            let eq_idx = rest
                .find('=')
                .ok_or_else(|| anyhow!("malformed Content-Type parameter: {rest}"))?;
            let key_raw = &rest[..eq_idx];
            ensure!(
                is_mime_token(key_raw),
                "invalid Content-Type parameter name: {key_raw}"
            );
            let key = key_raw.to_ascii_lowercase();
            rest = &rest[eq_idx + 1..];

            let (val, after) = if let Some(after_quote) = rest.strip_prefix('"') {
                parse_quoted_string(after_quote)?
            } else {
                let (tok, after) = match rest.find(';') {
                    Some(semi) => (&rest[..semi], &rest[semi..]),
                    None => (rest, ""),
                };
                let tok = tok.trim_end_matches([' ', '\t']);
                ensure!(
                    is_mime_token(tok),
                    "invalid Content-Type parameter value for {key}"
                );
                (tok.to_owned(), after)
            };

            ensure!(
                params.insert(key.clone(), val).is_none(),
                "duplicate Content-Type parameter: {key}"
            );

            let after = after.trim_start_matches([' ', '\t']);
            if after.is_empty() {
                break;
            }
            rest = after
                .strip_prefix(';')
                .ok_or_else(|| anyhow!("unexpected trailing characters in Content-Type"))?;
        }
    }

    Ok(ContentType { mime, params })
}

fn parse_quoted_string(s: &str) -> Result<(String, &str)> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Ok((out, &s[idx + 1..])),
            '\\' => {
                let (_, escaped) = chars
                    .next()
                    .ok_or_else(|| anyhow!("unterminated escape in quoted string"))?;
                ensure!(
                    escaped.is_ascii()
                        && (escaped == '\t' || (0x20..=0x7E).contains(&(escaped as u8))),
                    "invalid escaped character in quoted string"
                );
                out.push(escaped);
            }
            c if (c as u32) < 0x20 && c != '\t' || c == '\x7F' => {
                bail!("control character in quoted string");
            }
            c => out.push(c),
        }
    }
    bail!("unterminated quoted string in Content-Type");
}

fn validate_boundary(boundary: &str) -> Result<()> {
    ensure!(
        !boundary.is_empty() && boundary.len() <= MAX_BOUNDARY_LEN,
        "invalid multipart boundary length"
    );
    ensure!(
        !boundary.ends_with(' '),
        "multipart boundary cannot end with space"
    );
    ensure!(
        boundary.bytes().all(is_boundary_char),
        "multipart boundary contains invalid characters"
    );
    Ok(())
}

fn is_boundary_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b" '()+_,-./:=?".contains(&b)
}

fn is_mime_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_graphic() && !br#"()<>@,;:\"/[]?="#.contains(&b))
}

fn normalize_content_id(value: &str) -> Result<String> {
    let trimmed = value.trim();
    let inner = match (trimmed.strip_prefix('<'), trimmed.ends_with('>')) {
        (Some(rest), true) => &rest[..rest.len() - 1],
        (None, false) => trimmed,
        _ => bail!("malformed Content-ID/start value: {value}"),
    };
    ensure!(
        !inner.is_empty()
            && !inner
                .bytes()
                .any(|b| b <= 0x20 || b == 0x7F || b == b'<' || b == b'>'),
        "invalid Content-ID/start value: {value}"
    );
    Ok(inner.to_owned())
}

fn extract_first_multipart<'a>(body: &'a [u8], boundary: &str) -> Result<&'a [u8]> {
    let dash_boundary = format!("--{boundary}");
    let delim = dash_boundary.as_bytes();

    let mut current_start: Option<usize> = None;
    let mut pos = 0;

    while pos <= body.len() {
        let line_end = body[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|rel| pos + rel);
        let next_pos = match line_end {
            Some(nl) => nl + 1,
            None => body.len() + 1,
        };

        if body[pos..].starts_with(delim) {
            let after_delim = pos + delim.len();
            let raw_tail = match line_end {
                Some(nl) => {
                    if nl > pos && body[nl - 1] == b'\r' {
                        &body[after_delim..nl - 1]
                    } else {
                        &body[after_delim..nl]
                    }
                }
                None => &body[after_delim..],
            };
            ensure!(
                !raw_tail.contains(&b'\r'),
                "bare CR on multipart boundary line"
            );

            let (is_closing, padding) = match raw_tail.strip_prefix(b"--") {
                Some(rest) => (true, rest),
                None => (false, raw_tail),
            };
            ensure!(
                padding.iter().all(|&b| b == b' ' || b == b'\t'),
                "malformed multipart boundary delimiter line"
            );

            if let Some(part_start) = current_start {
                let content_end = if pos >= part_start + 2 && &body[pos - 2..pos] == b"\r\n" {
                    pos - 2
                } else if pos > part_start && body[pos - 1] == b'\n' {
                    pos - 1
                } else {
                    bail!("empty multipart section");
                };
                return Ok(&body[part_start..content_end]);
            }

            if is_closing {
                bail!("MHTML contains no parts");
            }

            let nl = line_end.ok_or_else(|| anyhow!("unterminated multipart boundary line"))?;
            current_start = Some(nl + 1);
        }

        pos = next_pos;
    }

    bail!("missing closing multipart boundary");
}

fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Result<Vec<&'a [u8]>> {
    let dash_boundary = format!("--{boundary}");
    let delim = dash_boundary.as_bytes();

    let mut parts = Vec::new();
    let mut current_start: Option<usize> = None;
    let mut pos = 0;

    while pos <= body.len() {
        let line_end = body[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|rel| pos + rel);
        let next_pos = match line_end {
            Some(nl) => nl + 1,
            None => body.len() + 1,
        };

        if body[pos..].starts_with(delim) {
            let after_delim = pos + delim.len();
            let raw_tail = match line_end {
                Some(nl) => {
                    if nl > pos && body[nl - 1] == b'\r' {
                        &body[after_delim..nl - 1]
                    } else {
                        &body[after_delim..nl]
                    }
                }
                None => &body[after_delim..],
            };
            ensure!(
                !raw_tail.contains(&b'\r'),
                "bare CR on multipart boundary line"
            );

            let (is_closing, padding) = match raw_tail.strip_prefix(b"--") {
                Some(rest) => (true, rest),
                None => (false, raw_tail),
            };
            ensure!(
                padding.iter().all(|&b| b == b' ' || b == b'\t'),
                "malformed multipart boundary delimiter line"
            );

            if let Some(part_start) = current_start {
                let content_end = if pos >= part_start + 2 && &body[pos - 2..pos] == b"\r\n" {
                    pos - 2
                } else if pos > part_start && body[pos - 1] == b'\n' {
                    pos - 1
                } else {
                    bail!("empty multipart section");
                };
                parts.push(&body[part_start..content_end]);
                ensure!(
                    parts.len() <= 1 + MAX_PARTS,
                    "MHTML exceeds maximum of {MAX_PARTS} resource parts"
                );
            }

            if is_closing {
                let epilogue = match line_end {
                    Some(nl) => &body[nl + 1..],
                    None => b"",
                };
                validate_epilogue(epilogue)?;
                return Ok(parts);
            }

            let nl = line_end.ok_or_else(|| anyhow!("unterminated multipart boundary line"))?;
            current_start = Some(nl + 1);
        }

        pos = next_pos;
    }

    bail!("missing closing multipart boundary");
}

fn validate_epilogue(epilogue: &[u8]) -> Result<()> {
    let mut pos = 0;
    while pos < epilogue.len() {
        let (line, _, next) = next_line(epilogue, pos)?;
        ensure!(
            line.iter().all(|&b| b == b' ' || b == b'\t'),
            "unexpected non-whitespace data after closing boundary"
        );
        pos = next;
    }
    Ok(())
}

fn decode_body(raw: &[u8], encoding: &str, max_bytes: usize) -> Result<Vec<u8>> {
    match encoding.to_ascii_lowercase().as_str() {
        "base64" => decode_base64(raw, max_bytes),
        "quoted-printable" => decode_quoted_printable(raw, max_bytes),
        "7bit" => {
            ensure!(
                raw.len() <= max_bytes,
                "part exceeds {max_bytes} byte limit"
            );
            ensure!(
                raw.iter().all(|&b| b != 0 && b <= 0x7F),
                "invalid byte in 7bit part"
            );
            Ok(raw.to_vec())
        }
        "8bit" => {
            ensure!(
                raw.len() <= max_bytes,
                "part exceeds {max_bytes} byte limit"
            );
            Ok(raw.to_vec())
        }
        other => bail!("unsupported Content-Transfer-Encoding: {other}"),
    }
}

fn decode_base64(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let cap = raw
        .len()
        .min((max_bytes / 3).saturating_mul(4).saturating_add(4));
    let mut clean = Vec::with_capacity(cap);
    let mut pos = 0;
    while pos < raw.len() {
        let (line, _, next) = next_line(raw, pos)?;
        clean.extend_from_slice(line);
        ensure!(
            (clean.len() / 4) * 3 <= max_bytes + 2,
            "base64 part exceeds {max_bytes} byte limit"
        );
        pos = next;
    }
    let decoded = BASE64
        .decode(&clean)
        .map_err(|e| anyhow!("invalid base64 body: {e}"))?;
    ensure!(
        decoded.len() <= max_bytes,
        "base64 part exceeds {max_bytes} byte limit"
    );
    Ok(decoded)
}

fn decode_quoted_printable(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len().min(max_bytes));
    let mut pos = 0;
    while pos < raw.len() {
        let (line, eol, next) = next_line(raw, pos)?;
        pos = next;

        let trimmed = if eol.is_empty() {
            line
        } else {
            let end = line
                .iter()
                .rposition(|&b| b != b' ' && b != b'\t')
                .map(|i| i + 1)
                .unwrap_or(0);
            &line[..end]
        };

        let mut i = 0;
        let mut soft_break = false;
        while i < trimmed.len() {
            ensure!(
                out.len() <= max_bytes,
                "quoted-printable part exceeds limit"
            );
            let b = trimmed[i];
            if b == b'=' {
                if i + 1 == trimmed.len() {
                    ensure!(!eol.is_empty(), "dangling '=' in quoted-printable body");
                    soft_break = true;
                    break;
                }
                ensure!(
                    i + 2 < trimmed.len(),
                    "truncated escape sequence in quoted-printable body"
                );
                let hi = hex_nibble(trimmed[i + 1])
                    .ok_or_else(|| anyhow!("invalid hex escape in quoted-printable body"))?;
                let lo = hex_nibble(trimmed[i + 2])
                    .ok_or_else(|| anyhow!("invalid hex escape in quoted-printable body"))?;
                out.push((hi << 4) | lo);
                i += 3;
            } else {
                ensure!(
                    b == b'\t' || (0x20..=0x7E).contains(&b),
                    "invalid byte in quoted-printable body"
                );
                out.push(b);
                i += 1;
            }
        }
        if !soft_break {
            out.extend_from_slice(eol);
        }
        ensure!(
            out.len() <= max_bytes,
            "quoted-printable part exceeds {max_bytes} byte limit"
        );
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn next_line(raw: &[u8], start: usize) -> Result<(&[u8], &[u8], usize)> {
    let slice = &raw[start..];
    match slice.iter().position(|&b| b == b'\n') {
        Some(rel_nl) => {
            let (line, eol) = if rel_nl > 0 && slice[rel_nl - 1] == b'\r' {
                (&slice[..rel_nl - 1], &slice[rel_nl - 1..rel_nl + 1])
            } else {
                (&slice[..rel_nl], &slice[rel_nl..rel_nl + 1])
            };
            ensure!(!line.contains(&b'\r'), "bare CR in MIME line");
            Ok((line, eol, start + rel_nl + 1))
        }
        None => {
            ensure!(!slice.contains(&b'\r'), "bare CR in MIME line");
            Ok((slice, b"", raw.len()))
        }
    }
}

#[cfg(test)]
mod tests;
