use super::*;

fn chromium_sample() -> Vec<u8> {
    let mut s = String::new();
    s.push_str("From: <Saved by Blink>\r\n");
    s.push_str("Snapshot-Content-Location: https://example.com/a\r\n");
    s.push_str("Subject: =?utf-8?Q?Hello?=\r\n");
    s.push_str("Date: Tue, 15 Dec 2026 08:00:00 +0800\r\n");
    s.push_str("MIME-Version: 1.0\r\n");
    s.push_str("Content-Type: multipart/related;\r\n");
    s.push_str("\ttype=\"text/html\";\r\n");
    s.push_str("\tboundary=\"----MultipartBoundary--abc123----\"\r\n");
    s.push_str("\r\n");
    s.push_str("This is a multi-part message in MIME format.\r\n\r\n");
    s.push_str("------MultipartBoundary--abc123----\r\n");
    s.push_str("Content-Type: text/html; charset=\"UTF-8\"\r\n");
    s.push_str("Content-ID: <frame-root@mhtml.blink>\r\n");
    s.push_str("Content-Transfer-Encoding: quoted-printable\r\n");
    s.push_str("Content-Location: https://example.com/a\r\n");
    s.push_str("\r\n");
    s.push_str("<html>=E4=B8=AD=\r\n=E6=96=87</html>\r\n");
    s.push_str("------MultipartBoundary--abc123----\r\n");
    s.push_str("Content-Type: image/png\r\n");
    s.push_str("Content-Transfer-Encoding: base64\r\n");
    s.push_str("Content-Location: https://example.com/dup.png\r\n");
    s.push_str("\r\n");
    s.push_str("AAEC\r\nAw==\r\n");
    s.push_str("------MultipartBoundary--abc123----\r\n");
    s.push_str("Content-Type: image/png\r\n");
    s.push_str("Content-Transfer-Encoding: base64\r\n");
    s.push_str("Content-Location: https://example.com/dup.png\r\n");
    s.push_str("\r\n");
    s.push_str("BAUG\r\n");
    s.push_str("------MultipartBoundary--abc123----\r\n");
    s.push_str("Content-Type: text/css; charset=utf-8\r\n");
    s.push_str("Content-Transfer-Encoding: 7bit\r\n");
    s.push_str("\r\n");
    s.push_str("body{margin:0}\r\n");
    s.push_str("------MultipartBoundary--abc123------\r\n");
    s.into_bytes()
}

#[test]
fn parses_chromium_mhtml_preserving_order_duplicates_and_missing_location() {
    let pkg = parse(&chromium_sample()).expect("valid chromium mhtml");
    assert_eq!(pkg.location, "https://example.com/a");
    assert_eq!(pkg.html, "<html>中文</html>".as_bytes());
    assert_eq!(pkg.parts.len(), 3);
    assert_eq!(
        pkg.parts[0],
        Part {
            location: Some("https://example.com/dup.png".to_owned()),
            mime: "image/png".to_owned(),
            bytes: vec![0, 1, 2, 3],
        }
    );
    assert_eq!(
        pkg.parts[1],
        Part {
            location: Some("https://example.com/dup.png".to_owned()),
            mime: "image/png".to_owned(),
            bytes: vec![4, 5, 6],
        }
    );
    assert_eq!(
        pkg.parts[2],
        Part {
            location: None,
            mime: "text/css".to_owned(),
            bytes: b"body{margin:0}".to_vec(),
        }
    );
}

#[test]
fn parses_lf_8bit_and_matching_start() {
    let raw = concat!(
        "Content-Type: multipart/related; type=\"text/html\";\n",
        " start=\"<root@local>\"; boundary=\"B-1\"\n\n",
        "--B-1\n",
        "Content-Type: text/html\n",
        "Content-ID: <root@local>\n",
        "Content-Transfer-Encoding: 8bit\n",
        "Content-Location: https://example.com/\n\n",
        "<p>你好</p>\n",
        "--B-1--\n",
    );
    let pkg = parse(raw.as_bytes()).expect("valid LF 8bit mhtml");
    assert_eq!(pkg.html, "<p>你好</p>".as_bytes());
    assert!(pkg.parts.is_empty());
}

#[test]
fn rejects_conflicting_start_content_base_nested_and_multi_html() {
    let bad_start = concat!(
            "Content-Type: multipart/related; type=\"text/html\"; start=\"<other>\"; boundary=\"B\"\n\n",
            "--B\nContent-Type: text/html\nContent-ID: <root>\nContent-Location: https://a/\n\n<p/>\n--B--\n",
        );
    assert!(parse(bad_start.as_bytes()).is_err());

    let top_base = concat!(
        "Content-Base: https://override/\n",
        "Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n",
        "--B\nContent-Type: text/html\nContent-Location: https://a/\n\n<p/>\n--B--\n",
    );
    assert!(parse(top_base.as_bytes()).is_err());

    let part_base = concat!(
            "Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n",
            "--B\nContent-Type: text/html\nContent-Base: https://x/\nContent-Location: https://a/\n\n<p/>\n--B--\n",
        );
    assert!(parse(part_base.as_bytes()).is_err());

    let nested = concat!(
        "Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n",
        "--B\nContent-Type: text/html\nContent-Location: https://a/\n\n<p/>\n",
        "--B\nContent-Type: multipart/mixed; boundary=\"X\"\n\nbody\n--B--\n",
    );
    assert!(parse(nested.as_bytes()).is_err());

    let multi_html = concat!(
        "Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n",
        "--B\nContent-Type: text/html\nContent-Location: https://a/\n\n<p/>\n",
        "--B\nContent-Type: text/html\nContent-Location: https://a/sub\n\n<p/>\n--B--\n",
    );
    assert!(parse(multi_html.as_bytes()).is_err());
}

#[test]
fn rejects_missing_closing_boundary_bad_encodings_and_missing_root_location() {
    let no_close = concat!(
        "Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n",
        "--B\nContent-Type: text/html\nContent-Location: https://a/\n\n<p/>\n",
    );
    assert!(parse(no_close.as_bytes()).is_err());

    let no_loc = concat!(
        "Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n",
        "--B\nContent-Type: text/html\n\n<p/>\n--B--\n",
    );
    assert!(parse(no_loc.as_bytes()).is_err());

    let bad_b64 = concat!(
        "Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n",
        "--B\nContent-Type: text/html\nContent-Location: https://a/\n\n<p/>\n",
        "--B\nContent-Type: image/png\nContent-Transfer-Encoding: base64\n\n!!!\n--B--\n",
    );
    assert!(parse(bad_b64.as_bytes()).is_err());

    let bad_qp = concat!(
            "Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n",
            "--B\nContent-Type: text/html\nContent-Transfer-Encoding: quoted-printable\nContent-Location: https://a/\n\n=ZZ\n--B--\n",
        );
    assert!(parse(bad_qp.as_bytes()).is_err());

    let non_utf8_html = b"Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n--B\nContent-Type: text/html\nContent-Transfer-Encoding: 8bit\nContent-Location: https://a/\n\n\xFF\xFE\n--B--\n";
    assert!(parse(non_utf8_html).is_err());

    let bad_7bit = b"Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n--B\nContent-Type: text/html\nContent-Transfer-Encoding: 7bit\nContent-Location: https://a/\n\n\x80\n--B--\n";
    assert!(parse(bad_7bit).is_err());
}

#[test]
fn enforces_part_count_and_size_limits() {
    let mut buf = String::from(
        "Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n\
             --B\nContent-Type: text/html\nContent-Location: https://a/\n\n<p/>\n",
    );
    for _ in 0..MAX_PARTS {
        buf.push_str("--B\nContent-Type: application/octet-stream\n\na\n");
    }
    let ok_512 = format!("{buf}--B--\n");
    assert_eq!(parse(ok_512.as_bytes()).unwrap().parts.len(), MAX_PARTS);

    let too_many = format!("{buf}--B\nContent-Type: application/octet-stream\n\na\n--B--\n");
    assert!(parse(too_many.as_bytes()).is_err());

    let mut big_html = Vec::from(
            &b"Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n\
               --B\nContent-Type: text/html\nContent-Transfer-Encoding: 8bit\nContent-Location: https://a/\n\n"[..],
        );
    big_html.resize(big_html.len() + MAX_HTML_BYTES + 1, b'a');
    big_html.extend_from_slice(b"\n--B--\n");
    assert!(parse(&big_html).is_err());

    let mut big_part = Vec::from(
        &b"Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n\
               --B\nContent-Type: text/html\nContent-Location: https://a/\n\n<p/>\n\
               --B\nContent-Type: application/octet-stream\nContent-Transfer-Encoding: 8bit\n\n"[..],
    );
    big_part.resize(big_part.len() + MAX_PART_BYTES + 1, b'b');
    big_part.extend_from_slice(b"\n--B--\n");
    assert!(parse(&big_part).is_err());

    let big_hdr = format!(
        "X-Pad: {}\nContent-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n\
             --B\nContent-Type: text/html\nContent-Location: https://a/\n\n<p/>\n--B--\n",
        "a".repeat(MAX_HEADER_BYTES)
    );
    assert!(parse(big_hdr.as_bytes()).is_err());

    let mut many_hdrs = String::new();
    for i in 0..MAX_HEADER_FIELDS {
        many_hdrs.push_str(&format!("X-H-{i}: v\n"));
    }
    many_hdrs.push_str(
        "Content-Type: multipart/related; type=\"text/html\"; boundary=\"B\"\n\n\
             --B\nContent-Type: text/html\nContent-Location: https://a/\n\n<p/>\n--B--\n",
    );
    assert!(parse(many_hdrs.as_bytes()).is_err());
}

#[test]
fn conflicting_snapshot_location_or_duplicate_root_metadata_is_rejected() {
    let sample = String::from_utf8(chromium_sample()).unwrap();
    for replacement in [
        "Snapshot-Content-Location: https://different.invalid/post",
        "Snapshot-Content-Location: https://example.com/a\r\nSnapshot-Content-Location: https://example.com/a",
    ] {
        let raw = sample.replacen("Snapshot-Content-Location: https://example.com/a",replacement,1);
        assert!(parse(raw.as_bytes()).is_err());
    }
}
