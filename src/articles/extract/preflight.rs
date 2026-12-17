//! Conservative work limits before constructing the HTML5 tree.
use super::{MAX_PREPARSE_NESTING, MAX_PREPARSE_TAGS};
use anyhow::{ensure, Result};

/// Linear-time pre-parse guard bounding tag count and open-tag nesting before HTML5 parsing.
pub(super) fn preflight_check(bytes: &[u8]) -> Result<()> {
    let (mut i, mut tags) = (0usize, 0usize);
    let mut open: Vec<&[u8]> = Vec::new();
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let next = bytes.get(i + 1).copied().unwrap_or(0);
        if next == b'!' {
            if bytes[i..].starts_with(b"<!--") {
                i = bytes[i + 4..]
                    .windows(3)
                    .position(|w| w == b"-->")
                    .map_or(bytes.len(), |p| i + 4 + p + 3);
                continue;
            }
            i += 2;
            continue;
        }
        let is_close = next == b'/';
        let start = i + 1 + usize::from(is_close);
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-') {
            end += 1;
        }
        if end == start {
            i += 1;
            continue;
        }
        let name = &bytes[start..end];
        let (mut j, mut quote) = (end, 0u8);
        while j < bytes.len() {
            let b = bytes[j];
            if quote != 0 {
                if b == quote {
                    quote = 0;
                }
            } else if b == b'"' || b == b'\'' {
                quote = b;
            } else if b == b'>' {
                break;
            }
            j += 1;
        }

        if is_close {
            let floor = open.len().saturating_sub(16);
            if let Some(pos) = open[floor..]
                .iter()
                .rposition(|t| t.eq_ignore_ascii_case(name))
            {
                open.truncate(floor + pos);
            }
        } else {
            tags += 1;
            ensure!(
                tags <= MAX_PREPARSE_TAGS,
                "HTML tag count exceeds pre-parse bound ({MAX_PREPARSE_TAGS})"
            );
            // HTML5 ignores self-closing syntax on non-void HTML elements.
            if !is_void_tag(name) {
                if is_raw_text_tag(name) {
                    i = skip_raw_text(bytes, (j + 1).min(bytes.len()), name);
                    continue;
                }
                if !(is_autoclose_tag(name)
                    && open.last().is_some_and(|t| t.eq_ignore_ascii_case(name)))
                {
                    open.push(name);
                    ensure!(
                        open.len() <= MAX_PREPARSE_NESTING,
                        "HTML tag nesting exceeds pre-parse bound ({MAX_PREPARSE_NESTING})"
                    );
                }
            }
        }
        i = (j + 1).min(bytes.len());
    }
    Ok(())
}

fn skip_raw_text(bytes: &[u8], mut i: usize, tag: &[u8]) -> usize {
    while i + 2 + tag.len() < bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + 2 + tag.len()].eq_ignore_ascii_case(tag)
        {
            return bytes[i + 2 + tag.len()..]
                .iter()
                .position(|&b| b == b'>')
                .map_or(bytes.len(), |p| i + 2 + tag.len() + p + 1);
        }
        i += 1;
    }
    bytes.len()
}

fn is_raw_text_tag(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"script") || name.eq_ignore_ascii_case(b"style")
}

fn is_autoclose_tag(name: &[u8]) -> bool {
    [
        b"p".as_slice(),
        b"li",
        b"dt",
        b"dd",
        b"tr",
        b"td",
        b"th",
        b"option",
    ]
    .iter()
    .any(|t| name.eq_ignore_ascii_case(t))
}

fn is_void_tag(name: &[u8]) -> bool {
    [
        b"area".as_slice(),
        b"base",
        b"br",
        b"col",
        b"embed",
        b"hr",
        b"img",
        b"input",
        b"link",
        b"meta",
        b"param",
        b"source",
        b"track",
        b"wbr",
    ]
    .iter()
    .any(|t| name.eq_ignore_ascii_case(t))
}
