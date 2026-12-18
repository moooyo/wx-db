//! Lazy playable media derivatives (`views/derivatives/<xx>/<sha256>.{ogg,webp}`)
//! paired with safe HTTP Range streaming from `crate::media_http`.
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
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

const MAX_NEG_CACHE_ENTRIES: usize = 4_096;
const FAILED_TRANSCODE_TTL: Duration = Duration::from_secs(600);
const MAX_CONCURRENT_TRANSCODES: usize = 4;

pub(crate) const TRANSCODE_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const ENRICH_CMD_TIMEOUT: Duration = Duration::from_secs(120);

fn wait_child_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    let mut sleep_ms = 5u64;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("subprocess timed out after {}s", timeout.as_secs());
        }
        let rem = deadline - now;
        std::thread::sleep(Duration::from_millis(sleep_ms).min(rem));
        sleep_ms = (sleep_ms * 2).min(50);
    }
}

/// Spawn `cmd` with null stdout/stderr (and optional piped stdin), killing and reaping the child
/// if it does not exit within `timeout`.
pub(crate) fn run_command_status_timeout(
    cmd: &mut Command,
    stdin_bytes: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<std::process::ExitStatus> {
    if stdin_bytes.is_some() {
        cmd.stdin(std::process::Stdio::piped());
    } else {
        cmd.stdin(std::process::Stdio::null());
    }
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn()?;
    let writer = stdin_bytes.map(|bytes| {
        let mut stdin = child.stdin.take().expect("piped stdin");
        std::thread::spawn(move || {
            let _ = std::io::Write::write_all(&mut stdin, &bytes);
        })
    });
    let status = wait_child_with_timeout(&mut child, timeout)?;
    if let Some(w) = writer {
        let _ = w.join();
    }
    Ok(status)
}

/// Spawn `cmd` with piped stdout/stderr (and optional piped stdin), draining all pipes concurrently
/// and killing + reaping the child if it does not exit within `timeout`.
pub(crate) fn run_command_output_timeout(
    cmd: &mut Command,
    stdin_bytes: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<std::process::Output> {
    if stdin_bytes.is_some() {
        cmd.stdin(std::process::Stdio::piped());
    } else {
        cmd.stdin(std::process::Stdio::null());
    }
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn()?;
    let writer = stdin_bytes.map(|bytes| {
        let mut stdin = child.stdin.take().expect("piped stdin");
        std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &bytes))
    });
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout_pipe, &mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stderr_pipe, &mut buf);
        buf
    });
    let status = wait_child_with_timeout(&mut child, timeout)?;
    if let Some(w) = writer {
        let _ = w.join();
    }
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Singleflight cache preventing duplicate concurrent transcodes of the same blob, plus bounded
/// global transcode concurrency and negative caches so passthrough transparent images and
/// broken/unsupported media don't repeatedly spawn external decoders or temp files on every request.
pub struct DerivativeCache {
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    passthrough_thumbs: Mutex<HashSet<String>>,
    failed_transcodes: Mutex<HashMap<String, Instant>>,
    transcode_sem: Arc<tokio::sync::Semaphore>,
}

impl Default for DerivativeCache {
    fn default() -> Self {
        Self {
            locks: Mutex::new(HashMap::new()),
            passthrough_thumbs: Mutex::new(HashSet::new()),
            failed_transcodes: Mutex::new(HashMap::new()),
            transcode_sem: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TRANSCODES)),
        }
    }
}

impl DerivativeCache {
    fn lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.locks.lock().expect("derivative lock map");
        if map.len() > 512 {
            map.retain(|_, v| Arc::strong_count(v) > 1);
        }
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn is_passthrough_thumb(&self, key: &str) -> bool {
        self.passthrough_thumbs
            .lock()
            .expect("passthrough_thumbs lock")
            .contains(key)
    }

    fn record_passthrough_thumb(&self, key: String) {
        let mut set = self
            .passthrough_thumbs
            .lock()
            .expect("passthrough_thumbs lock");
        if set.len() >= MAX_NEG_CACHE_ENTRIES {
            set.clear();
        }
        set.insert(key);
    }

    fn is_recent_failed_transcode(&self, key: &str) -> bool {
        let mut map = self
            .failed_transcodes
            .lock()
            .expect("failed_transcodes lock");
        if let Some(&ts) = map.get(key) {
            if ts.elapsed() < FAILED_TRANSCODE_TTL {
                return true;
            }
            map.remove(key);
        }
        false
    }

    fn record_failed_transcode(&self, key: String) {
        let mut map = self
            .failed_transcodes
            .lock()
            .expect("failed_transcodes lock");
        if map.len() >= MAX_NEG_CACHE_ENTRIES {
            map.clear();
        }
        map.insert(key, Instant::now());
    }

    /// Serve a blob from `objects/`, lazily transcoding SILK -> Ogg Opus or HEVC/HEIC -> WebP
    /// into `views/derivatives/` unless `raw == true` or external tools are unavailable.
    /// When `thumb` is provided (allowlisted longest-edge pixels), lazily generates and caches
    /// a compact lossy JPEG thumbnail (or lossless WebP when alpha transparency is present).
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

        if let Some(px) = thumb {
            if !ALLOWED_THUMB_SIZES.contains(&px) {
                return (
                    StatusCode::BAD_REQUEST,
                    "invalid thumb size; allowed values: 240, 480, 800",
                )
                    .into_response();
            }
        }

        let etag = if raw {
            format!("\"{sha256}-raw\"")
        } else if let Some(px) = thumb {
            format!("\"{sha256}-t{px}-v2\"")
        } else {
            format!("\"{sha256}\"")
        };

        if !tokio::fs::try_exists(&orig_path).await.unwrap_or(false) {
            return (StatusCode::NOT_FOUND, "blob not found").into_response();
        }

        if raw {
            if media_http::if_none_match_matches(headers, &etag) {
                return media_http::not_modified_response(&etag);
            }
            return match tokio::fs::File::open(&orig_path).await {
                Ok(file) => {
                    media_http::stream_with_etag(file.into_std().await, headers.clone(), Some(&etag))
                        .await
                }
                Err(_) => (StatusCode::NOT_FOUND, "unable to open blob").into_response(),
            };
        }

        if let Some(px) = thumb {
            // Fast path: check cached thumbnail BEFORE sniffing/opening the original object.
            if let Some(cached) = find_cached_thumbnail(paths, sha256, px).await {
                if media_http::if_none_match_matches(headers, &etag) {
                    return media_http::not_modified_response(&etag);
                }
                if let Ok(file) = tokio::fs::File::open(&cached).await {
                    return media_http::stream_with_etag(
                        file.into_std().await,
                        headers.clone(),
                        Some(&etag),
                    )
                    .await;
                }
            }
            let needs = detect_needs_transcode_async(&orig_path).await;
            let src_for_thumb = match needs {
                Some(TranscodeKind::HevcOrHeicToWebp) => self
                    .ensure_derivative(paths, sha256, &orig_path, TranscodeKind::HevcOrHeicToWebp)
                    .await
                    .ok(),
                Some(TranscodeKind::SilkToOpus | TranscodeKind::OpusRawV1ToOgg) | None => {
                    Some(orig_path.clone())
                }
            };
            if let Some(ref src) = src_for_thumb {
                if let Ok(thumb_path) = self.ensure_thumbnail(paths, sha256, src, px).await {
                    if media_http::if_none_match_matches(headers, &etag) {
                        return media_http::not_modified_response(&etag);
                    }
                    if let Ok(file) = tokio::fs::File::open(&thumb_path).await {
                        return media_http::stream_with_etag(
                            file.into_std().await,
                            headers.clone(),
                            Some(&etag),
                        )
                        .await;
                    }
                }
            }
            // Thumbnail generation (or prerequisite HEIC/HEVC transcode) failed: serve fallback
            // without immutable caching so browsers never pin a broken untranscoded payload.
            let fallback_path = src_for_thumb.unwrap_or(orig_path);
            return match tokio::fs::File::open(&fallback_path).await {
                Ok(file) => media_http::stream_no_store(file.into_std().await, headers.clone()).await,
                Err(_) => (StatusCode::NOT_FOUND, "unable to open blob").into_response(),
            };
        }

        let (target_path, is_fallback) = match detect_needs_transcode_async(&orig_path).await {
            Some(kind) => match self
                .ensure_derivative(paths, sha256, &orig_path, kind)
                .await
            {
                Ok(deriv) => (deriv, false),
                Err(_) => (orig_path, true),
            },
            None => (orig_path, false),
        };

        if !is_fallback && media_http::if_none_match_matches(headers, &etag) {
            return media_http::not_modified_response(&etag);
        }

        match tokio::fs::File::open(&target_path).await {
            Ok(file) if is_fallback => {
                media_http::stream_no_store(file.into_std().await, headers.clone()).await
            }
            Ok(file) => {
                media_http::stream_with_etag(file.into_std().await, headers.clone(), Some(&etag))
                    .await
            }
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
        let lock_key = format!("{sha256}:thumb:{max_edge}");
        if self.is_passthrough_thumb(&lock_key) {
            return Ok(src_path.to_path_buf());
        }
        if let Some(existing) = find_cached_thumbnail(paths, sha256, max_edge).await {
            return Ok(existing);
        }

        let gate = self.lock_for(&lock_key);
        let _guard = gate.lock().await;
        if self.is_passthrough_thumb(&lock_key) {
            return Ok(src_path.to_path_buf());
        }
        if let Some(existing) = find_cached_thumbnail(paths, sha256, max_edge).await {
            return Ok(existing);
        }

        let permit = self
            .transcode_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("transcode semaphore closed"))?;
        let shard = paths.derivatives_dir().join(&sha256[..2]);
        let dst_jpg = shard.join(format!("{sha256}.thumb-{max_edge}.v2.jpg"));
        let dst_webp = shard.join(format!("{sha256}.thumb-{max_edge}.v2.webp"));
        let src = src_path.to_path_buf();
        let (result_path, passthrough) = tokio::task::spawn_blocking(move || -> Result<(PathBuf, bool)> {
            let _permit = permit;
            let file = File::open(&src)?;
            let orig_len = file.metadata()?.len();
            let reader =
                image::ImageReader::new(std::io::BufReader::new(file)).with_guessed_format()?;
            let orig_fmt = reader.format();
            let is_web_static = matches!(
                orig_fmt,
                Some(image::ImageFormat::Jpeg | image::ImageFormat::Png | image::ImageFormat::WebP)
            );

            // Reuse the single opened BufReader<File> without reopening or re-sniffing:
            // inspect header dimensions via `into_decoder()` only when the compact short-circuit
            // can trigger, then decode directly from the same decoder if resizing is still needed.
            let img = if is_web_static && orig_len <= 48 * 1024 {
                let decoder = reader.into_decoder()?;
                let (orig_w, orig_h) = image::ImageDecoder::dimensions(&decoder);
                if orig_w <= max_edge && orig_h <= max_edge {
                    return Ok((src, true));
                }
                let mut limits = image::Limits::default();
                limits.reserve(image::ImageDecoder::total_bytes(&decoder))?;
                image::DynamicImage::from_decoder(decoder)?
            } else {
                reader.decode()?
            };
            let fits_bounds = img.width() <= max_edge && img.height() <= max_edge;
            let resized = if fits_bounds {
                img
            } else {
                img.resize(max_edge, max_edge, image::imageops::FilterType::Triangle)
            };

            if has_transparency(&resized) {
                let mut cursor = std::io::Cursor::new(Vec::with_capacity(16 * 1024));
                resized.write_to(&mut cursor, image::ImageFormat::WebP)?;
                let encoded = cursor.into_inner();
                if is_web_static && fits_bounds && encoded.len() as u64 >= orig_len {
                    return Ok((src, true));
                }
                fs::create_dir_all(&shard)?;
                let mut tmp = tempfile::Builder::new()
                    .prefix(".tmp-thumb-")
                    .suffix(".webp")
                    .tempfile_in(&shard)?;
                std::io::Write::write_all(&mut tmp, &encoded)?;
                tmp.persist(&dst_webp).map_err(|e| e.error)?;
                Ok((dst_webp, false))
            } else {
                let rgb = resized.to_rgb8();
                let mut buf = Vec::with_capacity(16 * 1024);
                let mut enc =
                    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 82);
                enc.encode(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                    image::ExtendedColorType::Rgb8,
                )?;
                if is_web_static && fits_bounds && buf.len() as u64 >= orig_len {
                    return Ok((src, true));
                }
                fs::create_dir_all(&shard)?;
                let mut tmp = tempfile::Builder::new()
                    .prefix(".tmp-thumb-")
                    .suffix(".jpg")
                    .tempfile_in(&shard)?;
                std::io::Write::write_all(&mut tmp, &buf)?;
                tmp.persist(&dst_jpg).map_err(|e| e.error)?;
                Ok((dst_jpg, false))
            }
        })
        .await??;
        if passthrough {
            self.record_passthrough_thumb(lock_key);
        }
        Ok(result_path)
    }

    async fn ensure_derivative(
        &self,
        paths: &ArchivePaths,
        sha256: &str,
        orig_path: &Path,
        kind: TranscodeKind,
    ) -> Result<PathBuf> {
        let ext = match kind {
            TranscodeKind::SilkToOpus | TranscodeKind::OpusRawV1ToOgg => "ogg",
            TranscodeKind::HevcOrHeicToWebp => "webp",
        };
        let shard = paths.derivatives_dir().join(&sha256[..2]);
        let dst = shard.join(format!("{sha256}.{ext}"));
        if tokio::fs::try_exists(&dst).await.unwrap_or(false) {
            return Ok(dst);
        }
        let fail_key = format!("{sha256}:{ext}");
        if self.is_recent_failed_transcode(&fail_key) {
            anyhow::bail!("recent transcode failure cached; falling back to original");
        }

        let gate = self.lock_for(sha256);
        let _guard = gate.lock().await;
        if tokio::fs::try_exists(&dst).await.unwrap_or(false) {
            return Ok(dst);
        }
        if self.is_recent_failed_transcode(&fail_key) {
            anyhow::bail!("recent transcode failure cached; falling back to original");
        }

        let permit = self
            .transcode_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("transcode semaphore closed"))?;
        let orig = orig_path.to_path_buf();
        let dst_clone = dst.clone();
        let ext_suffix = format!(".{ext}");
        let res = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            let _permit = permit;
            fs::create_dir_all(&shard)?;
            let tmp = tempfile::Builder::new()
                .prefix(".tmp-deriv-")
                .suffix(&ext_suffix)
                .tempfile_in(&shard)?;
            let ok = match kind {
                TranscodeKind::SilkToOpus => transcode_silk_to_opus(&orig, tmp.path()),
                TranscodeKind::OpusRawV1ToOgg => remux_opus_raw_v1_file(&orig, tmp.path()),
                TranscodeKind::HevcOrHeicToWebp => transcode_image_to_webp(&orig, tmp.path()),
            };
            if ok.is_ok() && tmp.path().is_file() {
                tmp.persist(&dst_clone).map_err(|e| e.error)?;
                Ok(dst_clone)
            } else {
                anyhow::bail!("transcode failed; falling back to original")
            }
        })
        .await?;
        if res.is_err() {
            self.record_failed_transcode(fail_key);
        }
        res
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscodeKind {
    SilkToOpus,
    OpusRawV1ToOgg,
    HevcOrHeicToWebp,
}

pub const OPUS_RAW_V1_MAGIC: &[u8; 13] = b"#!OPUS_RAW_V1";

/// Returns `true` if `head` starts with WeChat's `#!OPUS_RAW_V1` header (with optional 0x02 byte).
pub fn is_opus_raw_v1_bytes(head: &[u8]) -> bool {
    head.starts_with(OPUS_RAW_V1_MAGIC)
        || (head.first() == Some(&0x02) && head[1..].starts_with(OPUS_RAW_V1_MAGIC))
}

/// Returns `true` if `path` begins with WeChat's `#!OPUS_RAW_V1` header.
pub fn is_opus_raw_v1_file(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut head = [0u8; 16];
    let Ok(n) = f.read(&mut head) else {
        return false;
    };
    is_opus_raw_v1_bytes(&head[..n])
}

async fn find_cached_thumbnail(paths: &ArchivePaths, sha256: &str, max_edge: u32) -> Option<PathBuf> {
    let shard = paths.derivatives_dir().join(&sha256[..2]);
    let jpg = shard.join(format!("{sha256}.thumb-{max_edge}.v2.jpg"));
    if tokio::fs::try_exists(&jpg).await.unwrap_or(false) {
        return Some(jpg);
    }
    let webp = shard.join(format!("{sha256}.thumb-{max_edge}.v2.webp"));
    if tokio::fs::try_exists(&webp).await.unwrap_or(false) {
        return Some(webp);
    }
    None
}

fn has_transparency(img: &image::DynamicImage) -> bool {
    if !img.color().has_alpha() {
        return false;
    }
    img.to_rgba8().pixels().any(|p| p.0[3] < 255)
}

async fn detect_needs_transcode_async(path: &Path) -> Option<TranscodeKind> {
    use tokio::io::AsyncReadExt;
    let mut f = tokio::fs::File::open(path).await.ok()?;
    let mut head = [0u8; 16];
    let n = f.read(&mut head).await.ok()?;
    detect_needs_transcode_bytes(&head[..n])
}

/// Pick an in-memory scratch directory (`/dev/shm` on Linux when writable) to avoid SSD write
/// amplification for transient transcoding tempfiles.
fn scratch_temp_dir() -> Option<&'static Path> {
    #[cfg(target_os = "linux")]
    {
        static SHM_WRITABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let ok = *SHM_WRITABLE.get_or_init(|| {
            let shm = Path::new("/dev/shm");
            shm.is_dir() && tempfile::NamedTempFile::new_in(shm).is_ok()
        });
        if ok {
            return Some(Path::new("/dev/shm"));
        }
    }
    None
}

/// Create a transient scratch tempfile in `/dev/shm` when available on Linux, falling back to the
/// system temporary directory.
pub fn new_scratch_tempfile(suffix: &str) -> std::io::Result<tempfile::NamedTempFile> {
    if let Some(dir) = scratch_temp_dir() {
        let mut b = tempfile::Builder::new();
        if !suffix.is_empty() {
            b.suffix(suffix);
        }
        if let Ok(f) = b.tempfile_in(dir) {
            return Ok(f);
        }
    }
    let mut b = tempfile::Builder::new();
    if !suffix.is_empty() {
        b.suffix(suffix);
    }
    b.tempfile()
}

pub(crate) fn is_silk_bytes(h: &[u8]) -> bool {
    h.starts_with(b"\x02#!SILK_V3") || h.starts_with(b"#!SILK_V3")
}

pub(crate) fn is_raw_hevc_bytes(h: &[u8]) -> bool {
    h.starts_with(&[0x00, 0x00, 0x00, 0x01]) || h.starts_with(&[0x00, 0x00, 0x01])
}

pub(crate) fn is_heic_bytes(h: &[u8]) -> bool {
    h.len() >= 12
        && &h[4..8] == b"ftyp"
        && matches!(
            &h[8..12],
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
        )
}

fn detect_needs_transcode_bytes(h: &[u8]) -> Option<TranscodeKind> {
    // WeChat SILK v3 (optional leading 0x02 byte followed by "#!SILK_V3")
    if is_silk_bytes(h) {
        return Some(TranscodeKind::SilkToOpus);
    }
    // WeChat raw Opus framing ("#!OPUS_RAW_V1" + 3B metadata + LE16 length-prefixed Opus packets)
    if is_opus_raw_v1_bytes(h) {
        return Some(TranscodeKind::OpusRawV1ToOgg);
    }
    // Raw Annex-B HEVC (4-byte or 3-byte start code) from WXGF or HEIC ftyp box.
    if is_raw_hevc_bytes(h) || is_heic_bytes(h) {
        return Some(TranscodeKind::HevcOrHeicToWebp);
    }
    None
}

/// Decode a WeChat SILK v3 voice file (stripping the optional leading `0x02` byte) into a 24 kHz
/// mono 16-bit signed PCM scratch tempfile stored in `/dev/shm` when available on Linux.
pub fn decode_silk_to_pcm24k_scratch(src: &Path) -> Result<tempfile::NamedTempFile> {
    let mut src_file = File::open(src)?;
    let mut head = [0u8; 10];
    let mut n = 0usize;
    while n < head.len() {
        let k = src_file.read(&mut head[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    let _stripped_guard;
    let dec_input: &Path = if n == 10 && &head == b"\x02#!SILK_V3" {
        let mut f = new_scratch_tempfile(".silk")?;
        std::io::Write::write_all(&mut f, &head[1..n])?;
        std::io::copy(&mut src_file, &mut f)?;
        _stripped_guard = Some(f);
        _stripped_guard.as_ref().unwrap().path()
    } else {
        drop(src_file);
        _stripped_guard = None;
        src
    };

    let pcm_tmp = new_scratch_tempfile(".pcm")?;
    let mut cmd = Command::new("silk-v3-decoder");
    cmd.arg(dec_input)
        .arg(pcm_tmp.path())
        .args(["-Fs_API", "24000"]);
    let dec = run_command_status_timeout(&mut cmd, None, TRANSCODE_TIMEOUT)
        .context("failed to invoke silk-v3-decoder")?;
    anyhow::ensure!(dec.success(), "silk-v3-decoder exited with {dec}");
    Ok(pcm_tmp)
}

fn transcode_silk_to_opus(src: &Path, dst: &Path) -> Result<()> {
    let pcm_tmp = decode_silk_to_pcm24k_scratch(src)?;
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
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
    .arg(dst);
    let ff = run_command_status_timeout(&mut cmd, None, TRANSCODE_TIMEOUT)?;
    if !ff.success() {
        anyhow::bail!("ffmpeg opus encode failed");
    }
    Ok(())
}

/// Returns `true` when `slice` begins with an Annex-B HEVC VPS (`00 00 00 01 40 01`) whose
/// `general_profile_idc` is `4` (Format Range Extensions — used by WeChat dual-plane `wxgf\x12`
/// images for the leading monochrome alpha plane).
pub use wx_protocol::sniff::{raw_hevc_head_needs_reslice, raw_hevc_nal_offset};

/// If `src` is a raw Annex-B HEVC blob with a leading non-color prefix (ICC profile or dual-plane
/// WXGF monochrome alpha plane), return the resliced color HEVC stream starting at the main
/// VPS/SPS NAL unit. Returns `Ok(None)` when `src` can be passed to `ffmpeg` directly.
pub(crate) fn load_resliced_raw_hevc(src: &Path) -> Result<Option<Vec<u8>>> {
    let mut head = [0u8; 11];
    let head_len = File::open(src)
        .and_then(|mut f| f.read(&mut head))
        .unwrap_or(0);
    if !is_raw_hevc_bytes(&head[..head_len]) || !raw_hevc_head_needs_reslice(&head[..head_len]) {
        return Ok(None);
    }
    let raw = fs::read(src)?;
    Ok(raw_hevc_nal_offset(&raw)
        .filter(|&pos| pos > 0)
        .map(|pos| raw[pos..].to_vec()))
}

fn transcode_image_to_webp(src: &Path, dst: &Path) -> Result<()> {
    let mut head = [0u8; 4];
    let head_len = File::open(src)
        .and_then(|mut f| f.read(&mut head))
        .unwrap_or(0);
    let is_raw_hevc = is_raw_hevc_bytes(&head[..head_len]);
    if is_raw_hevc {
        if let Some(resliced) = load_resliced_raw_hevc(src)? {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-y", "-loglevel", "error", "-f", "hevc", "-i", "pipe:0"])
                .args(["-frames:v", "1", "-update", "1"])
                .arg(dst);
            let ff = run_command_status_timeout(&mut cmd, Some(resliced), TRANSCODE_TIMEOUT)?;
            if !ff.success() {
                anyhow::bail!("ffmpeg webp encode failed");
            }
            return Ok(());
        }
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error"]);
    if is_raw_hevc {
        cmd.args(["-f", "hevc"]);
    }
    cmd.arg("-i")
        .arg(src)
        .args(["-frames:v", "1", "-update", "1"])
        .arg(dst);
    let ff = run_command_status_timeout(&mut cmd, None, TRANSCODE_TIMEOUT)?;
    if !ff.success() {
        anyhow::bail!("ffmpeg webp encode failed");
    }
    Ok(())
}

fn remux_opus_raw_v1_file(src: &Path, dst: &Path) -> Result<()> {
    let raw = fs::read(src)?;
    let ogg = remux_opus_raw_v1_to_ogg(&raw)?;
    fs::write(dst, &ogg)?;
    Ok(())
}

/// Losslessly remux WeChat's `#!OPUS_RAW_V1` raw Opus frame stream into a standard RFC 7845 Ogg
/// Opus container (`audio/ogg`) in pure Rust with zero re-encoding.
///
/// Format:
/// - Optional leading `0x02` byte
/// - 13-byte magic `#!OPUS_RAW_V1`
/// - 3-byte header (`rate_code`, `channels`, `flags`) -> packets start at offset 16
/// - Repeated `(len: u16 LE, opus_packet: [u8; len])` until EOF
pub fn remux_opus_raw_v1_to_ogg(raw: &[u8]) -> Result<Vec<u8>> {
    let data = if raw.first() == Some(&0x02) && raw[1..].starts_with(OPUS_RAW_V1_MAGIC) {
        &raw[1..]
    } else if raw.starts_with(OPUS_RAW_V1_MAGIC) {
        raw
    } else {
        anyhow::bail!("not a #!OPUS_RAW_V1 stream");
    };
    if data.len() < 18 {
        anyhow::bail!("truncated #!OPUS_RAW_V1 stream");
    }

    let channels = match data[14] {
        1 | 2 => data[14],
        _ => 1,
    };

    let mut pos = 16usize;
    let mut packets: Vec<&[u8]> = Vec::new();
    while pos + 2 <= data.len() {
        let len = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if len == 0 || pos + len > data.len() {
            anyhow::bail!("invalid Opus packet length {len} at offset {}", pos - 2);
        }
        packets.push(&data[pos..pos + len]);
        pos += len;
    }
    if packets.is_empty() {
        anyhow::bail!("no Opus packets in #!OPUS_RAW_V1 stream");
    }

    const SERIAL: u32 = 0x5758_4442; // "WXDB"
    let mut out = Vec::with_capacity(data.len() + packets.len() * 32 + 128);

    // Page 0: OpusHead (RFC 7845 Section 5.1, BOS flag 0x02)
    let mut opus_head = Vec::with_capacity(19);
    opus_head.extend_from_slice(b"OpusHead");
    opus_head.push(1); // version
    opus_head.push(channels);
    opus_head.extend_from_slice(&312u16.to_le_bytes()); // standard 6.5ms pre-skip at 48 kHz
    opus_head.extend_from_slice(&48_000u32.to_le_bytes()); // input sample rate hint
    opus_head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    opus_head.push(0); // channel mapping family 0 (mono/stereo)
    write_ogg_page(&mut out, &opus_head, 0x02, 0, SERIAL, 0);

    // Page 1: OpusTags (RFC 7845 Section 5.2)
    let vendor = b"wx-db";
    let mut opus_tags = Vec::with_capacity(16 + vendor.len());
    opus_tags.extend_from_slice(b"OpusTags");
    opus_tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    opus_tags.extend_from_slice(vendor);
    opus_tags.extend_from_slice(&0u32.to_le_bytes()); // 0 user comments
    write_ogg_page(&mut out, &opus_tags, 0x00, 0, SERIAL, 1);

    let mut granule: u64 = 0;
    let mut seq: u32 = 2;
    let total = packets.len();
    for (i, pkt) in packets.into_iter().enumerate() {
        granule = granule.saturating_add(opus_packet_samples_48k(pkt));
        let header_type = if i + 1 == total { 0x04 } else { 0x00 }; // EOS on last page
        write_ogg_page(&mut out, pkt, header_type, granule, SERIAL, seq);
        seq = seq.wrapping_add(1);
    }

    Ok(out)
}

/// Compute total 48 kHz samples encoded in a single RFC 6716 Opus packet from its TOC byte.
fn opus_packet_samples_48k(pkt: &[u8]) -> u64 {
    let Some(&toc) = pkt.first() else {
        return 960;
    };
    let cfg = toc >> 3;
    let frame_samples: u64 = if cfg < 12 {
        [480, 960, 1920, 2880][(cfg & 3) as usize]
    } else if cfg < 16 {
        if (cfg & 1) == 0 {
            480
        } else {
            960
        }
    } else {
        [120, 240, 480, 960][(cfg & 3) as usize]
    };
    let nframes: u64 = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => pkt.get(1).map(|b| (b & 0x3F).max(1) as u64).unwrap_or(1),
    };
    frame_samples * nframes
}

fn write_ogg_page(
    out: &mut Vec<u8>,
    payload: &[u8],
    header_type: u8,
    granule: u64,
    serial: u32,
    seq: u32,
) {
    let mut segs: Vec<u8> = Vec::with_capacity(payload.len() / 255 + 1);
    let mut rem = payload.len();
    while rem >= 255 {
        segs.push(255);
        rem -= 255;
    }
    segs.push(rem as u8);

    let start = out.len();
    out.extend_from_slice(b"OggS");
    out.push(0); // stream structure version
    out.push(header_type);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
    out.push(segs.len() as u8);
    out.extend_from_slice(&segs);
    out.extend_from_slice(payload);

    let crc = ogg_crc32(&out[start..]);
    out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
}

fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remuxes_wechat_opus_raw_v1_to_valid_ogg_opus_pages() -> Result<()> {
        let mut raw = Vec::new();
        raw.extend_from_slice(OPUS_RAW_V1_MAGIC);
        raw.extend_from_slice(&[0x02, 0x01, 0x00]); // 1 channel
        // Two 20ms CELT FB mono Opus packets (TOC = 0xB8 -> 960 samples @ 48 kHz each)
        let pkt1 = [0xB8u8, 0x11, 0x22, 0x33];
        let pkt2 = [0xB8u8, 0x44, 0x55, 0x66, 0x77];
        raw.extend_from_slice(&(pkt1.len() as u16).to_le_bytes());
        raw.extend_from_slice(&pkt1);
        raw.extend_from_slice(&(pkt2.len() as u16).to_le_bytes());
        raw.extend_from_slice(&pkt2);

        assert!(is_opus_raw_v1_bytes(&raw));
        let ogg = remux_opus_raw_v1_to_ogg(&raw)?;
        assert!(ogg.starts_with(b"OggS"));
        // Verify OpusHead BOS page, OpusTags page, and 2 audio pages with cumulative granule 1920.
        assert!(ogg.windows(8).any(|w| w == b"OpusHead"));
        assert!(ogg.windows(8).any(|w| w == b"OpusTags"));
        let page_count = ogg.windows(4).filter(|w| *w == b"OggS").count();
        assert_eq!(page_count, 4);
        // Find last OggS page and check EOS flag (0x04) & granule == 1920
        let last_pos = ogg.windows(4).rposition(|w| w == b"OggS").unwrap();
        assert_eq!(ogg[last_pos + 5], 0x04);
        let granule = u64::from_le_bytes(ogg[last_pos + 6..last_pos + 14].try_into().unwrap());
        assert_eq!(granule, 1920);
        Ok(())
    }

    #[test]
    fn raw_hevc_nal_offset_skips_leading_icc_profile_prefix() {
        // Normal HEVC VPS at byte 0.
        let direct = [0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01];
        assert_eq!(raw_hevc_nal_offset(&direct), Some(0));

        // Legacy WXGF blob starting with spurious `00 00 00 01 16 CC XYZ ` ICC profile before VPS.
        let mut icc_prefixed = vec![0x00, 0x00, 0x00, 0x01, 0x16, 0xCC, b'X', b'Y', b'Z', b' '];
        icc_prefixed.resize(2375, 0x00);
        icc_prefixed.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x03]);
        assert!(raw_hevc_head_needs_reslice(&icc_prefixed[..11]));
        assert_eq!(raw_hevc_nal_offset(&icc_prefixed), Some(2375));

        // Dual-plane `wxgf\x12` blob: Plane 1 = monochrome alpha (profile_idc = 4),
        // Plane 2 = Main 4:2:0 color image (profile_idc = 1).
        let mut dual_plane = vec![
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x04, 0x08,
        ];
        dual_plane.resize(177, 0x11);
        dual_plane.extend_from_slice(&[
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60,
        ]);
        assert!(raw_hevc_head_needs_reslice(&dual_plane[..11]));
        assert_eq!(raw_hevc_nal_offset(&dual_plane), Some(177));
    }

    #[test]
    fn detect_needs_transcode_accepts_3byte_hevc_and_all_heic_brands() {
        assert_eq!(
            detect_needs_transcode_bytes(&[0x00, 0x00, 0x01, 0x40, 0x01]),
            Some(TranscodeKind::HevcOrHeicToWebp)
        );
        for brand in [b"heic", b"heix", b"hevc", b"hevx", b"mif1", b"msf1"] {
            let mut hdr = Vec::from(&b"\x00\x00\x00\x18ftyp"[..]);
            hdr.extend_from_slice(brand);
            assert_eq!(
                detect_needs_transcode_bytes(&hdr),
                Some(TranscodeKind::HevcOrHeicToWebp),
                "expected HEIC brand {:?} to trigger WebP transcode",
                std::str::from_utf8(brand)
            );
        }
    }

    #[test]
    fn subprocess_timeout_kills_hanging_child() {
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let start = Instant::now();
        let err = run_command_status_timeout(&mut cmd, None, Duration::from_millis(80))
            .expect_err("hanging subprocess must time out");
        assert!(err.to_string().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn failed_transcode_fallback_uses_no_store_and_skips_304() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = ArchivePaths::new(tmp.path());
        fs::create_dir_all(paths.objects_dir())?;
        // Truncated #!OPUS_RAW_V1 triggers deterministic pure-Rust remux failure.
        let (sha, _) = objects::put_bytes(&paths, b"#!OPUS_RAW_V1bad")?;
        let cache = DerivativeCache::default();

        let resp = cache
            .serve_blob(&paths, &sha, false, None, &HeaderMap::new())
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(resp.headers().get(axum::http::header::ETAG).is_none());

        let mut inm_headers = HeaderMap::new();
        inm_headers.insert(
            axum::http::header::IF_NONE_MATCH,
            axum::http::HeaderValue::from_str(&format!("\"{sha}\""))?,
        );
        let resp_inm = cache
            .serve_blob(&paths, &sha, false, None, &inm_headers)
            .await;
        assert_eq!(
            resp_inm.status(),
            StatusCode::OK,
            "failed transcode fallback must not short-circuit 304 Not Modified"
        );
        assert_eq!(
            resp_inm
                .headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        Ok(())
    }
}
