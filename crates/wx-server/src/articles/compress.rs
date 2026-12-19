//! Format-aware lossless image compression (PNG & animated GIF -> lossless WebP) via `ffmpeg`.
//!
//! Pixel output is strictly lossless (`-lossless 1`); the original bytes are always kept if
//! `ffmpeg` is unavailable, times out, fails, or produces a file that is not strictly smaller.

use std::{fs, io::Write as _, process::Command, time::Duration};

use crate::{media::run_command_status_timeout, media_http::is_valid_raster_image};

const MAX_LOSSLESS_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const PNG_ENCODE_TIMEOUT: Duration = Duration::from_secs(30);
const GIF_ENCODE_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) fn is_png_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n"
}

pub(crate) fn is_gif_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a")
}

pub(crate) fn is_webp_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

/// Attempts lossless WebP re-encoding for PNG and GIF images. Returns the re-encoded WebP bytes
/// only when strictly smaller than `bytes` and verified as a valid WebP raster image; otherwise
/// returns `bytes` unchanged.
pub(crate) fn optimize_lossless_image(bytes: Vec<u8>) -> Vec<u8> {
    let (ext, codec, timeout, is_anim) = if is_png_bytes(&bytes) {
        (".png", "libwebp", PNG_ENCODE_TIMEOUT, false)
    } else if is_gif_bytes(&bytes) {
        (".gif", "libwebp_anim", GIF_ENCODE_TIMEOUT, true)
    } else {
        return bytes;
    };

    match try_encode_lossless_webp(&bytes, ext, codec, timeout, is_anim) {
        Some(webp)
            if webp.len() < bytes.len()
                && webp.len() <= MAX_LOSSLESS_IMAGE_BYTES
                && is_webp_bytes(&webp)
                && is_valid_raster_image(&webp) =>
        {
            webp
        }
        _ => bytes,
    }
}

fn try_encode_lossless_webp(
    bytes: &[u8],
    src_ext: &str,
    codec: &str,
    timeout: Duration,
    is_anim: bool,
) -> Option<Vec<u8>> {
    let mut src = tempfile::Builder::new()
        .prefix("wx-lossless-src-")
        .suffix(src_ext)
        .tempfile()
        .ok()?;
    src.write_all(bytes).ok()?;
    src.flush().ok()?;

    let dst = tempfile::Builder::new()
        .prefix("wx-lossless-dst-")
        .suffix(".webp")
        .tempfile()
        .ok()?;

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-y", "-i"])
        .arg(src.path())
        .args(["-c:v", codec, "-lossless", "1", "-compression_level", "4"]);
    if is_anim {
        cmd.args(["-loop", "0"]);
    }
    cmd.args(["-f", "webp"]).arg(dst.path());

    let status = run_command_status_timeout(&mut cmd, None, timeout).ok()?;
    if !status.success() {
        return None;
    }
    fs::read(dst.path()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_png_gif_bytes_pass_through_unchanged() {
        let jpeg = b"\xFF\xD8\xFF\xE0\x00\x10JFIF".to_vec();
        assert_eq!(optimize_lossless_image(jpeg.clone()), jpeg);
        let webp = b"RIFF\x10\x00\x00\x00WEBPVP8 ".to_vec();
        assert_eq!(optimize_lossless_image(webp.clone()), webp);
    }
}
