//! Official-account HTML5 DOM extraction, MHTML parsing, push XML extraction,
//! polite offline HTTP capture, import, and safe offline HTML rendering.
use std::io::Read as _;

use anyhow::{Context, Result};

pub mod compact;
pub(crate) mod compress;
pub mod extract;
pub mod fetch;
pub mod import;
pub mod mhtml;
pub use wx_protocol::push;
pub mod render;

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const ARTICLE_HTML_ZSTD_LEVEL: i32 = 15;

/// Compress fetched UTF-8 article HTML with zstd before writing it into `objects/`.
pub(crate) fn encode_archived_html(raw: &[u8]) -> Result<Vec<u8>> {
    zstd::bulk::compress(raw, ARTICLE_HTML_ZSTD_LEVEL).context("zstd compress article HTML")
}

/// Decode archived article HTML bytes from `objects/`, transparently decompressing zstd blobs
/// up to `extract::MAX_INPUT_BYTES` while leaving plain HTML or `.mhtml` containers untouched.
pub(crate) fn decode_archived_html(raw: Vec<u8>) -> Result<Vec<u8>> {
    if !raw.starts_with(&ZSTD_MAGIC) {
        return Ok(raw);
    }
    let decoder = zstd::stream::read::Decoder::new(raw.as_slice())
        .context("open zstd decoder for archived article HTML")?;
    let mut out = Vec::new();
    decoder
        .take((extract::MAX_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut out)
        .context("zstd decompress archived article HTML")?;
    anyhow::ensure!(
        out.len() <= extract::MAX_INPUT_BYTES,
        "decompressed article HTML exceeds MAX_INPUT_BYTES"
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archived_html_roundtrips_zstd_and_passes_through_plain_html() -> Result<()> {
        let html = format!(
            "<!DOCTYPE html><html><body><div id=\"js_content\">{}</div></body></html>",
            "<p>repeated WeChat article markup</p>".repeat(500)
        );
        let compressed = encode_archived_html(html.as_bytes())?;
        assert!(compressed.starts_with(&ZSTD_MAGIC));
        assert!(compressed.len() * 10 < html.len());
        assert_eq!(decode_archived_html(compressed)?, html.as_bytes());
        assert_eq!(
            decode_archived_html(html.as_bytes().to_vec())?,
            html.as_bytes()
        );
        Ok(())
    }
}
