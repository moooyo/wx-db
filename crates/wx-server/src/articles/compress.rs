//! Format-aware lossless image compression (PNG & animated GIF -> lossless WebP) via `ffmpeg`.
//!
//! Pixel output is strictly lossless (`-lossless 1`); the original bytes are always kept if
//! `ffmpeg` is unavailable, times out, fails, or produces a file that is not strictly smaller.

use std::{
    fs,
    io::{Cursor, Write as _},
    process::Command,
    time::Duration,
};

use crate::{media::run_command_status_timeout, media_http::is_valid_raster_image};

const MAX_LOSSLESS_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_LOSSLESS_IMAGE_DIMENSION: u32 = 16_384;
const MAX_LOSSLESS_IMAGE_PIXELS: u64 = 32_000_000;
const MAX_LOSSLESS_FFMPEG_PIXELS_ARG: &str = "32000000";
const MAX_LOSSLESS_FFMPEG_FS_ARG: &str = "33554432";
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

fn image_dimensions_within_bounds(bytes: &[u8]) -> bool {
    let Ok(reader) = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format() else {
        return false;
    };
    let Ok((width, height)) = reader.into_dimensions() else {
        return false;
    };
    width > 0
        && height > 0
        && width <= MAX_LOSSLESS_IMAGE_DIMENSION
        && height <= MAX_LOSSLESS_IMAGE_DIMENSION
        && u64::from(width) * u64::from(height) <= MAX_LOSSLESS_IMAGE_PIXELS
}

/// Attempts lossless WebP re-encoding for PNG and GIF images. Returns the re-encoded WebP bytes
/// only when strictly smaller than `bytes` and verified as a valid WebP raster image; otherwise
/// returns `bytes` unchanged.
pub(crate) fn optimize_lossless_image(bytes: Vec<u8>) -> Vec<u8> {
    if bytes.len() > MAX_LOSSLESS_IMAGE_BYTES {
        return bytes;
    }
    let (ext, codec, timeout, is_anim) = if is_png_bytes(&bytes) {
        (".png", "libwebp", PNG_ENCODE_TIMEOUT, false)
    } else if is_gif_bytes(&bytes) {
        (".gif", "libwebp_anim", GIF_ENCODE_TIMEOUT, true)
    } else {
        return bytes;
    };

    if !image_dimensions_within_bounds(&bytes) {
        return bytes;
    }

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
    cmd.args([
        "-v",
        "error",
        "-y",
        "-max_pixels",
        MAX_LOSSLESS_FFMPEG_PIXELS_ARG,
        "-i",
    ])
    .arg(src.path())
    .args(["-c:v", codec, "-lossless", "1", "-compression_level", "4"]);
    if is_anim {
        cmd.args(["-loop", "0"]);
    }
    cmd.args(["-fs", MAX_LOSSLESS_FFMPEG_FS_ARG, "-f", "webp"])
        .arg(dst.path());

    let status = run_command_status_timeout(&mut cmd, None, timeout).ok()?;
    if !status.success() {
        return None;
    }
    let out_len = fs::metadata(dst.path()).ok()?.len();
    if out_len == 0 || out_len > MAX_LOSSLESS_IMAGE_BYTES as u64 {
        return None;
    }
    crate::media::read_file_bounded(dst.path(), MAX_LOSSLESS_IMAGE_BYTES as u64).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if (crc & 1) != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn synthetic_png_header(width: u32, height: u32) -> Vec<u8> {
        let mut png = Vec::from(&b"\x89PNG\r\n\x1a\n"[..]);
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&png_crc32(&ihdr).to_be_bytes());
        // Minimal empty IDAT + IEND chunks so the PNG header parser completes before pixel decode.
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IDAT");
        png.extend_from_slice(&png_crc32(b"IDAT").to_be_bytes());
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&png_crc32(b"IEND").to_be_bytes());
        png
    }

    #[test]
    fn non_png_gif_bytes_pass_through_unchanged() {
        let jpeg = b"\xFF\xD8\xFF\xE0\x00\x10JFIF".to_vec();
        assert_eq!(optimize_lossless_image(jpeg.clone()), jpeg);
        let webp = b"RIFF\x10\x00\x00\x00WEBPVP8 ".to_vec();
        assert_eq!(optimize_lossless_image(webp.clone()), webp);
    }

    #[test]
    fn oversized_png_dimensions_are_rejected_before_ffmpeg() {
        assert!(image_dimensions_within_bounds(&synthetic_png_header(100, 100)));
        assert!(!image_dimensions_within_bounds(&synthetic_png_header(
            MAX_LOSSLESS_IMAGE_DIMENSION + 1,
            1
        )));
        assert!(!image_dimensions_within_bounds(&synthetic_png_header(
            1,
            MAX_LOSSLESS_IMAGE_DIMENSION + 1
        )));
        assert!(!image_dimensions_within_bounds(&synthetic_png_header(
            8_000, 5_000
        )));
        let bomb = synthetic_png_header(20_000, 20_000);
        assert_eq!(optimize_lossless_image(bomb.clone()), bomb);
    }
}
