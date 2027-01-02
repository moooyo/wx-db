//! Conservative work limits before constructing the HTML5 tree.
use super::{MAX_PREPARSE_NESTING, MAX_PREPARSE_TAGS};
use anyhow::{ensure, Result};

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagAttrState {
    BeforeAttrName,
    AttrName,
    AfterAttrName,
    BeforeAttrValue,
    UnquotedAttrValue,
    QuotedAttrValue(u8),
}

/// Linear-time pre-parse guard bounding tag count and open-tag nesting before HTML5 parsing.
pub(super) fn preflight_check(bytes: &[u8]) -> Result<()> {
    check_html_bounds(bytes, MAX_PREPARSE_TAGS, MAX_PREPARSE_NESTING).map(|_| ())
}

/// Linear-time pre-parse guard bounding tag count (`max_tags`) and open-tag nesting (`max_nesting`).
/// Returns the number of start tags observed when within bounds.
pub(super) fn check_html_bounds(
    bytes: &[u8],
    max_tags: usize,
    max_nesting: usize,
) -> Result<usize> {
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
                i = skip_html_comment(bytes, i);
                continue;
            }
            i += 2;
            continue;
        }
        let is_close = next == b'/';
        let start = i + 1 + usize::from(is_close);
        if !bytes.get(start).is_some_and(u8::is_ascii_alphabetic) {
            i += 1;
            continue;
        }
        // Per WHATWG HTML5 Tag name state, tag names continue until ASCII whitespace, `/`, or `>`.
        let mut end = start;
        while end < bytes.len()
            && !bytes[end].is_ascii_whitespace()
            && bytes[end] != b'/'
            && bytes[end] != b'>'
        {
            end += 1;
        }
        let name = &bytes[start..end];

        // Scan tag attributes per WHATWG HTML5 states: quotes ONLY enter quoted-attribute mode
        // in Before-attribute-value state (immediately after `=` + optional ASCII whitespace),
        // so `<div ">` or `<div a=x">` closes immediately at `>` instead of swallowing tags.
        let mut j = end;
        let mut state = TagAttrState::BeforeAttrName;
        while j < bytes.len() {
            let b = bytes[j];
            match state {
                TagAttrState::BeforeAttrName => {
                    if b == b'>' {
                        break;
                    } else if b.is_ascii_whitespace() || b == b'/' {
                        // Stay in BeforeAttrName.
                    } else {
                        state = TagAttrState::AttrName;
                    }
                }
                TagAttrState::AttrName => {
                    if b == b'>' {
                        break;
                    } else if b == b'=' {
                        state = TagAttrState::BeforeAttrValue;
                    } else if b.is_ascii_whitespace() {
                        state = TagAttrState::AfterAttrName;
                    } else if b == b'/' {
                        state = TagAttrState::BeforeAttrName;
                    }
                }
                TagAttrState::AfterAttrName => {
                    if b == b'>' {
                        break;
                    } else if b == b'=' {
                        state = TagAttrState::BeforeAttrValue;
                    } else if b.is_ascii_whitespace() {
                        // Stay in AfterAttrName.
                    } else if b == b'/' {
                        state = TagAttrState::BeforeAttrName;
                    } else {
                        state = TagAttrState::AttrName;
                    }
                }
                TagAttrState::BeforeAttrValue => {
                    if b == b'>' {
                        break;
                    } else if b.is_ascii_whitespace() {
                        // Stay in BeforeAttrValue.
                    } else if b == b'"' || b == b'\'' {
                        state = TagAttrState::QuotedAttrValue(b);
                    } else {
                        state = TagAttrState::UnquotedAttrValue;
                    }
                }
                TagAttrState::UnquotedAttrValue => {
                    if b == b'>' {
                        break;
                    } else if b.is_ascii_whitespace() {
                        state = TagAttrState::BeforeAttrName;
                    }
                }
                TagAttrState::QuotedAttrValue(q) => {
                    if b == q {
                        state = TagAttrState::BeforeAttrName;
                    }
                }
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
                tags <= max_tags,
                "HTML tag count exceeds pre-parse bound ({max_tags})"
            );
            // HTML5 ignores self-closing syntax on non-void HTML elements, except foreign content
            // (e.g. `<svg><script/>`), so do not skip raw text on self-closing `<script/>`/`<style/>`.
            let self_closing = j > end && j < bytes.len() && bytes[j - 1] == b'/';
            if !is_void_tag(name) {
                if !self_closing && is_raw_text_tag(name) {
                    i = skip_raw_text(bytes, (j + 1).min(bytes.len()), name);
                    continue;
                }
                if !(is_autoclose_tag(name)
                    && open.last().is_some_and(|t| t.eq_ignore_ascii_case(name)))
                {
                    open.push(name);
                    ensure!(
                        open.len() <= max_nesting,
                        "HTML tag nesting exceeds pre-parse bound ({max_nesting})"
                    );
                }
            }
        }
        i = (j + 1).min(bytes.len());
    }
    Ok(tags)
}

/// Skip an HTML5 comment starting at `<!--`, handling abrupt-closing comments (`<!-->`, `<!--->`)
/// as well as normal `-->` and bang-closing `--!>` terminators.
fn skip_html_comment(bytes: &[u8], start: usize) -> usize {
    let body = start + 4;
    if bytes.get(body) == Some(&b'>') {
        return body + 1;
    }
    if bytes[body..].starts_with(b"->") {
        return body + 2;
    }
    let mut p = body;
    while p + 2 < bytes.len() {
        if bytes[p] == b'-' && bytes[p + 1] == b'-' {
            if bytes[p + 2] == b'>' {
                return p + 3;
            }
            if bytes.get(p + 2) == Some(&b'!') && bytes.get(p + 3) == Some(&b'>') {
                return p + 4;
            }
        }
        p += 1;
    }
    bytes.len()
}

fn skip_raw_text(bytes: &[u8], mut i: usize, tag: &[u8]) -> usize {
    while i + 2 + tag.len() < bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + 2 + tag.len()].eq_ignore_ascii_case(tag)
        {
            let after = bytes[i + 2 + tag.len()];
            if after.is_ascii_whitespace() || after == b'/' || after == b'>' {
                return bytes[i + 2 + tag.len()..]
                    .iter()
                    .position(|&b| b == b'>')
                    .map_or(bytes.len(), |p| i + 2 + tag.len() + p + 1);
            }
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
