//! Lazy playable media derivatives (`views/derivatives/<xx>/<sha256>.{ogg,webp}`)
//! paired with safe HTTP Range streaming from `crate::media_http`.
use std::{
    collections::HashMap,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};

use anyhow::Result;
use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};

use crate::{db::ArchivePaths, media_http, objects};

/// Allowed thumbnail edge sizes (longest edge in pixels) to prevent cache amplification DoS.
pub const ALLOWED_THUMB_SIZES: &[u32] = &[240, 480, 800];

/// Check whether an external CLI tool is available on PATH (used for honest status reporting).
pub fn tool_available(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Singleflight cache preventing duplicate concurrent transcodes of the same blob.
#[derive(Default)]
pub struct DerivativeCache {
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl DerivativeCache {
    fn lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.locks.lock().expect("derivative lock map");
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Serve a blob from `objects/`, lazily transcoding SILK -> Ogg Opus or HEVC/HEIC -> WebP
    /// into `views/derivatives/` unless `raw == true` or external tools are unavailable.
    /// When `thumb` is provided (allowlisted longest-edge pixels), lazily generates and caches
    /// a WebP thumbnail.
    pub async fn serve_blob(
        &self,
        paths: &ArchivePaths,
        sha256: &str,
        raw: bool,
        thumb: Option<u32>,
        headers: &HeaderMap,
    ) -> Response {
        let Ok(orig_path) = objects::object_path(paths, sha256) else {
            return (StatusCode::BAD_REQUEST, "invalid sha256").into_response();
        };
        if !orig_path.is_file() {
            return (StatusCode::NOT_FOUND, "blob not found").into_response();
        }

        if let Some(px) = thumb {
            if !ALLOWED_THUMB_SIZES.contains(&px) {
                return (
                    StatusCode::BAD_REQUEST,
                    "invalid thumb size; allowed values: 240, 480, 800",
                )
                    .into_response();
            }
            if !raw {
                // First ensure HEVC/HEIC is converted to a standard image if needed.
                let src_for_thumb = match detect_needs_transcode(&orig_path) {
                    Some(TranscodeKind::HevcOrHeicToWebp) => self
                        .ensure_derivative(paths, sha256, &orig_path, TranscodeKind::HevcOrHeicToWebp)
                        .await
                        .unwrap_or_else(|_| orig_path.clone()),
                    Some(TranscodeKind::SilkToOpus) => orig_path.clone(),
                    None => orig_path.clone(),
                };
                if let Ok(thumb_path) = self
                    .ensure_thumbnail(paths, sha256, &src_for_thumb, px)
                    .await
                {
                    if let Ok(file) = File::open(&thumb_path) {
                        return media_http::stream(file, headers.clone()).await;
                    }
                }
            }
        }

        let target_path = if raw {
            orig_path
        } else {
            match detect_needs_transcode(&orig_path) {
                Some(TranscodeKind::SilkToOpus) => self
                    .ensure_derivative(paths, sha256, &orig_path, TranscodeKind::SilkToOpus)
                    .await
                    .unwrap_or(orig_path),
                Some(TranscodeKind::HevcOrHeicToWebp) => self
                    .ensure_derivative(paths, sha256, &orig_path, TranscodeKind::HevcOrHeicToWebp)
                    .await
                    .unwrap_or(orig_path),
                None => orig_path,
            }
        };

        match File::open(&target_path) {
            Ok(file) => media_http::stream(file, headers.clone()).await,
            Err(_) => (StatusCode::NOT_FOUND, "unable to open blob").into_response(),
        }
    }

    async fn ensure_thumbnail(
        &self,
        paths: &ArchivePaths,
        sha256: &str,
        src_path: &Path,
        max_edge: u32,
    ) -> Result<PathBuf> {
        let shard = paths.derivatives_dir().join(&sha256[..2]);
        let dst = shard.join(format!("{sha256}.thumb-{max_edge}.webp"));
        if dst.is_file() {
            return Ok(dst);
        }

        let lock_key = format!("{sha256}:thumb:{max_edge}");
        let gate = self.lock_for(&lock_key);
        let _guard = gate.lock().await;
        if dst.is_file() {
            return Ok(dst);
        }

        let src = src_path.to_path_buf();
        let dst_clone = dst.clone();
        tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            fs::create_dir_all(&shard)?;
            let img = image::ImageReader::open(&src)?
                .with_guessed_format()?
                .decode()?;
            let resized = if img.width() > max_edge || img.height() > max_edge {
                img.resize(max_edge, max_edge, image::imageops::FilterType::Triangle)
            } else {
                img
            };
            let tmp = tempfile::NamedTempFile::new_in(&shard)?;
            let tmp_out = tmp.path().with_extension("webp");
            resized.save_with_format(&tmp_out, image::ImageFormat::WebP)?;
            fs::rename(&tmp_out, &dst_clone)?;
            Ok(dst_clone)
        })
        .await?
    }

    async fn ensure_derivative(
        &self,
        paths: &ArchivePaths,
        sha256: &str,
        orig_path: &Path,
        kind: TranscodeKind,
    ) -> Result<PathBuf> {
        let ext = match kind {
            TranscodeKind::SilkToOpus => "ogg",
            TranscodeKind::HevcOrHeicToWebp => "webp",
        };
        let shard = paths.derivatives_dir().join(&sha256[..2]);
        let dst = shard.join(format!("{sha256}.{ext}"));
        if dst.is_file() {
            return Ok(dst);
        }

        let gate = self.lock_for(sha256);
        let _guard = gate.lock().await;
        if dst.is_file() {
            return Ok(dst);
        }

        let orig = orig_path.to_path_buf();
        let dst_clone = dst.clone();
        tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            fs::create_dir_all(&shard)?;
            let tmp = tempfile::NamedTempFile::new_in(&shard)?;
            let tmp_out = tmp.path().with_extension(ext);
            let ok = match kind {
                TranscodeKind::SilkToOpus => transcode_silk_to_opus(&orig, &tmp_out),
                TranscodeKind::HevcOrHeicToWebp => transcode_image_to_webp(&orig, &tmp_out),
            };
            if ok.is_ok() && tmp_out.is_file() {
                fs::rename(&tmp_out, &dst_clone)?;
                Ok(dst_clone)
            } else {
                let _ = fs::remove_file(&tmp_out);
                anyhow::bail!("transcode failed; falling back to original")
            }
        })
        .await?
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscodeKind {
    SilkToOpus,
    HevcOrHeicToWebp,
}

fn detect_needs_transcode(path: &Path) -> Option<TranscodeKind> {
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 16];
    let n = f.read(&mut head).ok()?;
    let h = &head[..n];
    // WeChat SILK v3 (optional leading 0x02 byte followed by "#!SILK_V3")
    if h.starts_with(b"\x02#!SILK_V3") || h.starts_with(b"#!SILK_V3") {
        return Some(TranscodeKind::SilkToOpus);
    }
    // Raw Annex-B HEVC from WXGF or HEIC ftyp box.
    if h.starts_with(&[0x00, 0x00, 0x00, 0x01])
        || (h.len() >= 12
            && &h[4..8] == b"ftyp"
            && matches!(&h[8..12], b"heic" | b"heix" | b"mif1"))
    {
        return Some(TranscodeKind::HevcOrHeicToWebp);
    }
    None
}

fn transcode_silk_to_opus(src: &Path, dst: &Path) -> Result<()> {
    // Strip WeChat's leading 0x02 byte when present so any standard SILK v3 SDK decoder accepts it.
    let raw = fs::read(src)?;
    let _stripped_guard;
    let dec_input: &Path = if raw.starts_with(b"\x02#!SILK_V3") {
        let mut f = tempfile::NamedTempFile::new()?;
        std::io::Write::write_all(&mut f, &raw[1..])?;
        _stripped_guard = Some(f);
        _stripped_guard.as_ref().unwrap().path()
    } else {
        _stripped_guard = None;
        src
    };

    let pcm_tmp = tempfile::NamedTempFile::new()?;
    let dec = Command::new("silk-v3-decoder")
        .arg(dec_input)
        .arg(pcm_tmp.path())
        .args(["-Fs_API", "24000"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if !dec.success() {
        anyhow::bail!("silk-v3-decoder failed");
    }
    let ff = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "s16le",
            "-ar",
            "24000",
            "-ac",
            "1",
            "-i",
        ])
        .arg(pcm_tmp.path())
        .args(["-c:a", "libopus", "-b:a", "24k"])
        .arg(dst)
        .status()?;
    if !ff.success() {
        anyhow::bail!("ffmpeg opus encode failed");
    }
    Ok(())
}

fn transcode_image_to_webp(src: &Path, dst: &Path) -> Result<()> {
    let mut head = [0u8; 4];
    let is_raw_hevc = File::open(src)
        .and_then(|mut f| f.read(&mut head))
        .map(|n| {
            (n >= 4 && head == [0x00, 0x00, 0x00, 0x01])
                || (n >= 3 && head[..3] == [0x00, 0x00, 0x01])
        })
        .unwrap_or(false);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error"]);
    if is_raw_hevc {
        cmd.args(["-f", "hevc"]);
    }
    let ff = cmd
        .arg("-i")
        .arg(src)
        .args(["-frames:v", "1", "-update", "1"])
        .arg(dst)
        .status()?;
    if !ff.success() {
        anyhow::bail!("ffmpeg webp encode failed");
    }
    Ok(())
}
