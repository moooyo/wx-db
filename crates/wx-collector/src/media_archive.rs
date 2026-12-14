use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use md5::{Digest, Md5};
use prost::Message as ProstMessage;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use wx_core::{EvidenceEventKind, MediaEnrichmentEnvelope};
use wx_store::{MediaCas, NewEvidenceEvent};

use crate::dat::{
    decrypt_dat, detect_image_type, parse_wxgf, DatDecryptOptions, ImageType, WxgfContent,
};
use crate::error::CollectorError;

/// Default maximum document size archived automatically under `ArchivePolicy::SelectiveArchive`.
pub const DEFAULT_MAX_DOC_BYTES: u64 = 20 * 1024 * 1024;

/// 4-byte protobuf field marker preceding a 32-char lowercase hex MD5 in `MessageResourceInfo.packed_info`.
const RESOURCE_MD5_MARKER: &[u8; 4] = b"\x12\x22\x0a\x20";

#[cfg(target_os = "macos")]
const MACOS_VISION_OCR_SWIFT: &str = r#"import Foundation
import ImageIO
import Vision

guard CommandLine.arguments.count > 1 else {
    fputs("missing image path\n", stderr)
    exit(2)
}

let url = URL(fileURLWithPath: CommandLine.arguments[1])
guard let src = CGImageSourceCreateWithURL(url as CFURL, nil),
      let cgImage = CGImageSourceCreateImageAtIndex(src, 0, nil) else {
    fputs("failed to decode image\n", stderr)
    exit(1)
}

let request = VNRecognizeTextRequest()
request.recognitionLevel = .accurate
request.recognitionLanguages = ["zh-Hans", "zh-Hant", "en-US"]
request.usesLanguageCorrection = true

let handler = VNImageRequestHandler(cgImage: cgImage, options: [:])
try handler.perform([request])

var lines: [String] = []
var segments: [[String: Any]] = []
var confSum: Double = 0.0
var confCount: Int = 0

for obs in request.results ?? [] {
    guard let top = obs.topCandidates(1).first else { continue }
    let text = top.string.trimmingCharacters(in: .whitespacesAndNewlines)
    if text.isEmpty { continue }
    lines.append(text)
    let conf = Double(top.confidence)
    confSum += conf
    confCount += 1
    let box = obs.boundingBox
    segments.append([
        "text": text,
        "confidence": conf,
        "box": [box.origin.x, box.origin.y, box.size.width, box.size.height],
    ])
}

let payload: [String: Any] = [
    "text": lines.joined(separator: "\n"),
    "confidence": confCount > 0 ? (confSum / Double(confCount)) : 0.0,
    "segments": segments,
]
let json = try JSONSerialization.data(withJSONObject: payload, options: [])
if let out = String(data: json, encoding: .utf8) {
    print(out)
}
"#;

// ---------------------------------------------------------------------------
// 1. Upstream WeChat 4.2.1 Media Extraction Helpers
// ---------------------------------------------------------------------------

#[derive(ProstMessage)]
struct PackedInfoProto {
    #[prost(message, optional, tag = "3")]
    image: Option<PackedImageInfoProto>,
    #[prost(message, optional, tag = "4")]
    video: Option<PackedVideoInfoProto>,
}

#[derive(ProstMessage)]
struct PackedImageInfoProto {
    #[prost(bytes = "vec", optional, tag = "4")]
    md5: Option<Vec<u8>>,
}

#[derive(ProstMessage)]
struct PackedVideoInfoProto {
    #[prost(bytes = "vec", optional, tag = "8")]
    md5: Option<Vec<u8>>,
}

/// Resolved media entry from WeChat 4.2.1 `hardlink.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardlinkMediaEntry {
    pub media_type: String,
    pub md5: String,
    pub file_name: String,
    pub file_size: i64,
    pub modify_time: i64,
    pub dir1: String,
    pub dir2: String,
    pub rel_path: String,
}

/// Decode `(image_md5, video_md5)` from a WeChat 4.x `packed_info_data` protobuf blob.
///
/// Upstream wire layout:
/// - Image MD5: `tag 3 -> tag 4`
/// - Video MD5: `tag 4 -> tag 8`
pub fn extract_md5_from_packed_info_proto(blob: &[u8]) -> (Option<String>, Option<String>) {
    if blob.is_empty() {
        return (None, None);
    }
    let Ok(proto) = PackedInfoProto::decode(blob) else {
        return (None, None);
    };
    let image_md5 = proto
        .image
        .and_then(|img| img.md5)
        .and_then(|raw| normalize_md5_bytes(&raw));
    let video_md5 = proto
        .video
        .and_then(|vid| vid.md5)
        .and_then(|raw| normalize_md5_bytes(&raw));
    (image_md5, video_md5)
}

fn normalize_md5_bytes(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    if text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(text.to_ascii_lowercase())
    } else {
        None
    }
}

/// Extract a 32-char lowercase hex MD5 from `message_resource.db`'s `MessageResourceInfo.packed_info`.
///
/// Primarily searches for the `\x12\x22\x0a\x20` marker followed by 32 lowercase hex characters,
/// falling back to the first standalone contiguous 32-character hex sequence if no marker is found.
pub fn extract_md5_from_resource_db(
    conn: &Connection,
    local_id: i64,
) -> Result<Option<String>, CollectorError> {
    let cols = table_columns(conn, "MessageResourceInfo")?;
    if cols.is_empty() {
        return Ok(None);
    }

    let id_col = if cols.iter().any(|c| c == "message_local_id") {
        "message_local_id"
    } else if cols.iter().any(|c| c == "local_id") {
        "local_id"
    } else {
        return Ok(None);
    };

    if !cols.iter().any(|c| c == "packed_info") {
        return Ok(None);
    }

    let sql = format!("SELECT packed_info FROM MessageResourceInfo WHERE {id_col} = ?1 LIMIT 1");
    let blob: Option<Option<Vec<u8>>> = conn
        .query_row(&sql, params![local_id], |row| row.get(0))
        .optional()?;

    Ok(blob.flatten().and_then(|b| extract_md5_from_resource_packed_info(&b)))
}

fn extract_md5_from_resource_packed_info(blob: &[u8]) -> Option<String> {
    // Primary pass: exact `\x12\x22\x0a\x20` marker + 32 lowercase ASCII hex bytes.
    if blob.len() >= RESOURCE_MD5_MARKER.len() + 32 {
        let mut search_from = 0;
        while search_from + RESOURCE_MD5_MARKER.len() + 32 <= blob.len() {
            let Some(rel) = blob[search_from..]
                .windows(RESOURCE_MD5_MARKER.len())
                .position(|w| w == RESOURCE_MD5_MARKER)
            else {
                break;
            };
            let start = search_from + rel + RESOURCE_MD5_MARKER.len();
            let candidate = &blob[start..start + 32];
            if candidate.iter().all(|&b| is_lower_hex(b)) {
                return std::str::from_utf8(candidate).ok().map(str::to_owned);
            }
            search_from += rel + 1;
        }
    }

    // Fallback 1: standalone contiguous run of 32 lowercase ASCII hex bytes.
    if let Some(found) = find_contiguous_hex_32(blob, true) {
        return Some(found);
    }
    // Fallback 2: standalone contiguous run of 32 case-insensitive ASCII hex bytes.
    find_contiguous_hex_32(blob, false)
}

fn is_lower_hex(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'a'..=b'f')
}

fn find_contiguous_hex_32(blob: &[u8], lowercase_only: bool) -> Option<String> {
    let mut i = 0;
    while i < blob.len() {
        let matches_pred = |b: u8| {
            if lowercase_only {
                is_lower_hex(b)
            } else {
                b.is_ascii_hexdigit()
            }
        };
        if !matches_pred(blob[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < blob.len() && matches_pred(blob[i]) {
            i += 1;
        }
        if i - start == 32 {
            if let Ok(s) = std::str::from_utf8(&blob[start..i]) {
                return Some(s.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Extract a SILK voice payload from WeChat `media_*.db`'s `VoiceInfo.voice_data` table.
pub fn extract_voice_from_media_db(
    conn: &Connection,
    svr_id: &str,
) -> Result<Option<Vec<u8>>, CollectorError> {
    if !table_exists(conn, "VoiceInfo")? {
        return Ok(None);
    }
    let blob: Option<Option<Vec<u8>>> = conn
        .query_row(
            "SELECT voice_data FROM VoiceInfo WHERE svr_id = ?1 OR CAST(svr_id AS TEXT) = ?1 LIMIT 1",
            params![svr_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(blob.flatten().filter(|b| !b.is_empty()))
}

/// Query WeChat `hardlink.db` across `{media_type}_hardlink_info_v4` and `_v3` joined with `dir2id`.
///
/// `media_type` must be one of `"image"`, `"video"`, or `"file"`. For `"image"`, entries ending
/// with `_h.dat` (HD original) are sorted before standard `.dat` and `_t.dat` thumbnails.
pub fn query_hardlink_entries(
    conn: &Connection,
    media_type: &str,
    key: &str,
) -> Result<Vec<HardlinkMediaEntry>, CollectorError> {
    if !matches!(media_type, "image" | "video" | "file") {
        return Err(CollectorError::InvalidMedia(format!(
            "unsupported hardlink media_type '{media_type}'"
        )));
    }

    let dir_cols = table_columns(conn, "dir2id")?;
    let has_dir2id = !dir_cols.is_empty();
    let dir_id_col = if dir_cols.iter().any(|c| c == "id") {
        "id"
    } else {
        "rowid"
    };
    let dir_val_col = if dir_cols.iter().any(|c| c == "username") {
        "username"
    } else if dir_cols.iter().any(|c| c == "dir") {
        "dir"
    } else if dir_cols.iter().any(|c| c == "name") {
        "name"
    } else {
        "username"
    };

    let candidate_tables = [
        format!("{media_type}_hardlink_info_v4"),
        format!("{media_type}_hardlink_info_v3"),
    ];

    let mut entries = Vec::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();

    for table in candidate_tables {
        if !table_exists(conn, &table)? {
            continue;
        }
        let sql = if has_dir2id {
            format!(
                "SELECT COALESCE(h.md5, ''), COALESCE(h.file_name, ''),
                        COALESCE(h.file_size, 0), COALESCE(h.modify_time, 0),
                        COALESCE(d1.{dir_val_col}, ''), COALESCE(d2.{dir_val_col}, '')
                 FROM {table} h
                 LEFT JOIN dir2id d1 ON h.dir1 = d1.{dir_id_col}
                 LEFT JOIN dir2id d2 ON h.dir2 = d2.{dir_id_col}
                 WHERE LOWER(h.md5) = LOWER(?1) OR h.file_name = ?1"
            )
        } else {
            format!(
                "SELECT COALESCE(h.md5, ''), COALESCE(h.file_name, ''),
                        COALESCE(h.file_size, 0), COALESCE(h.modify_time, 0),
                        '', ''
                 FROM {table} h
                 WHERE LOWER(h.md5) = LOWER(?1) OR h.file_name = ?1"
            )
        };

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![key], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;

        for row in rows {
            let (md5, file_name, file_size, modify_time, dir1, dir2) = row?;
            if file_name.is_empty() {
                continue;
            }
            if !seen.insert((dir1.clone(), dir2.clone(), file_name.clone())) {
                continue;
            }
            let rel_path = build_hardlink_rel_path(media_type, &dir1, &dir2, &file_name);
            entries.push(HardlinkMediaEntry {
                media_type: media_type.to_string(),
                md5: md5.to_ascii_lowercase(),
                file_name,
                file_size,
                modify_time,
                dir1,
                dir2,
                rel_path,
            });
        }
    }

    if media_type == "image" {
        entries.sort_by(|a, b| {
            image_variant_priority(&a.file_name)
                .cmp(&image_variant_priority(&b.file_name))
                .then_with(|| b.file_size.cmp(&a.file_size))
                .then_with(|| b.modify_time.cmp(&a.modify_time))
                .then_with(|| a.file_name.cmp(&b.file_name))
        });
    } else {
        entries.sort_by(|a, b| {
            b.file_size
                .cmp(&a.file_size)
                .then_with(|| b.modify_time.cmp(&a.modify_time))
                .then_with(|| a.file_name.cmp(&b.file_name))
        });
    }

    Ok(entries)
}

fn image_variant_priority(file_name: &str) -> u8 {
    if file_name.ends_with("_h.dat") {
        0
    } else if file_name.ends_with(".dat") && !file_name.ends_with("_t.dat") {
        1
    } else if file_name.ends_with("_t.dat") {
        2
    } else {
        3
    }
}

fn build_hardlink_rel_path(media_type: &str, dir1: &str, dir2: &str, file_name: &str) -> String {
    match media_type {
        "image" => match (dir1.is_empty(), dir2.is_empty()) {
            (false, false) => format!("msg/attach/{dir1}/{dir2}/Img/{file_name}"),
            (false, true) => format!("msg/attach/{dir1}/Img/{file_name}"),
            (true, false) => format!("msg/attach/{dir2}/Img/{file_name}"),
            (true, true) => format!("msg/attach/{file_name}"),
        },
        "video" => match (dir1.is_empty(), dir2.is_empty()) {
            (false, false) => format!("msg/video/{dir1}/{dir2}/{file_name}"),
            (false, true) => format!("msg/video/{dir1}/{file_name}"),
            (true, false) => format!("msg/video/{dir2}/{file_name}"),
            (true, true) => format!("msg/video/{file_name}"),
        },
        _ => match (dir1.is_empty(), dir2.is_empty()) {
            (false, false) => format!("msg/file/{dir1}/{dir2}/{file_name}"),
            (false, true) => format!("msg/file/{dir1}/{file_name}"),
            (true, false) => format!("msg/file/{dir2}/{file_name}"),
            (true, true) => format!("msg/file/{file_name}"),
        },
    }
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool, CollectorError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            params![table],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>, CollectorError> {
    if !table_exists(conn, table)? {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut cols = Vec::new();
    for r in rows {
        cols.push(r?);
    }
    Ok(cols)
}

// ---------------------------------------------------------------------------
// 2. Tiered CAS Media Archiver
// ---------------------------------------------------------------------------

/// Tiered media archival policy controlling which WeChat media variants are copied into `MediaCas`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ArchivePolicy {
    /// Only index metadata pointers without writing blobs into `MediaCas`.
    IndexOnly,
    /// Default balanced policy: always archive thumbnails, video posters, voice notes,
    /// receipt/payment images, documents `<= max_doc_bytes`, and all variants from
    /// `starred_talkers`; keep large original videos and non-starred full-size originals on-demand.
    SelectiveArchive {
        max_doc_bytes: u64,
        starred_talkers: Vec<String>,
    },
    /// Archive every discovered media variant into `MediaCas`.
    FullArchive,
}

impl Default for ArchivePolicy {
    fn default() -> Self {
        Self::SelectiveArchive {
            max_doc_bytes: DEFAULT_MAX_DOC_BYTES,
            starred_talkers: Vec::new(),
        }
    }
}

impl ArchivePolicy {
    /// Convenience constructor for the default `SelectiveArchive` policy.
    pub fn selective() -> Self {
        Self::default()
    }

    /// Check whether a talker wxid or talker MD5 directory name is starred.
    pub fn is_talker_starred(&self, talker_or_md5: &str) -> bool {
        let Self::SelectiveArchive { starred_talkers, .. } = self else {
            return matches!(self, Self::FullArchive);
        };
        if talker_or_md5.is_empty() || starred_talkers.is_empty() {
            return false;
        }
        let target_lower = talker_or_md5.to_ascii_lowercase();
        starred_talkers.iter().any(|starred| {
            if starred.eq_ignore_ascii_case(&target_lower) {
                return true;
            }
            let mut hasher = Md5::new();
            hasher.update(starred.as_bytes());
            hex::encode(hasher.finalize()) == target_lower
        })
    }

    /// Decide whether a discovered media variant should be archived into `MediaCas`.
    pub fn should_archive(
        &self,
        media_kind: &str,
        variant_role: &str,
        byte_size: u64,
        talker_or_md5: Option<&str>,
        is_receipt_or_payment: bool,
    ) -> bool {
        match self {
            Self::IndexOnly => false,
            Self::FullArchive => true,
            Self::SelectiveArchive { max_doc_bytes, .. } => {
                if let Some(talker) = talker_or_md5 {
                    if self.is_talker_starred(talker) {
                        return true;
                    }
                }
                if is_receipt_or_payment {
                    return true;
                }
                if matches!(variant_role, "thumb" | "poster") {
                    return true;
                }
                match media_kind {
                    "voice" => true,
                    "file" => byte_size <= *max_doc_bytes,
                    "video" => false,
                    "image" => false,
                    _ => byte_size <= *max_doc_bytes,
                }
            }
        }
    }
}

/// Metadata returned when a WeChat media variant is decoded and written into `MediaCas`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedVariant {
    pub variant_role: String,
    pub wechat_rel_path: String,
    pub sha256: String,
    pub cas_rel_path: String,
    pub mime_type: String,
    pub byte_size: u64,
    pub newly_archived: bool,
}

/// Decode a WeChat `.dat` (or extensionless `Rec/` image) file, unpack embedded JPG/PNG from
/// `wxgf` containers when present, and persist the decoded payload into `MediaCas`.
pub fn archive_dat_image(
    dat_path: &Path,
    rel_path: &str,
    variant_role: &str,
    opts: &DatDecryptOptions,
    cas: &MediaCas,
) -> Result<ArchivedVariant, CollectorError> {
    let raw = fs::read(dat_path)?;
    if raw.is_empty() {
        return Err(CollectorError::InvalidMedia(format!(
            "empty image file: {}",
            dat_path.display()
        )));
    }

    let (mut payload, mut ext) = match decrypt_dat(&raw, opts) {
        Ok(decoded) => (decoded.data, decoded.image_type.ext()),
        Err(err) => {
            // Plaintext BMP is not in XOR magic table; allow direct pass-through if already BMP.
            if detect_image_type(&raw) == ImageType::Bmp {
                (raw, ImageType::Bmp.ext())
            } else {
                return Err(err);
            }
        }
    };

    if ext == "wxgf" {
        if let Ok(WxgfContent::EmbeddedImage {
            data: embedded,
            ext: embedded_ext,
        }) = parse_wxgf(&payload)
        {
            payload = embedded;
            ext = embedded_ext;
        }
    }

    let mime_type = mime_for_ext(ext);
    let byte_size = payload.len() as u64;
    let (sha256, cas_rel_path, newly_archived) = cas
        .put_bytes(&payload, ext)
        .map_err(|e| CollectorError::InvalidMedia(format!("cas write failed: {e}")))?;

    Ok(ArchivedVariant {
        variant_role: variant_role.to_string(),
        wechat_rel_path: rel_path.to_string(),
        sha256,
        cas_rel_path,
        mime_type: mime_type.to_string(),
        byte_size,
        newly_archived,
    })
}

fn archive_raw_file(
    file_path: &Path,
    rel_path: &str,
    variant_role: &str,
    cas: &MediaCas,
) -> Result<ArchivedVariant, CollectorError> {
    let payload = fs::read(file_path)?;
    if payload.is_empty() {
        return Err(CollectorError::InvalidMedia(format!(
            "empty media file: {}",
            file_path.display()
        )));
    }
    let ext = infer_raw_extension(file_path, &payload);
    let mime_type = mime_for_ext(&ext);
    let byte_size = payload.len() as u64;
    let (sha256, cas_rel_path, newly_archived) = cas
        .put_bytes(&payload, &ext)
        .map_err(|e| CollectorError::InvalidMedia(format!("cas write failed: {e}")))?;

    Ok(ArchivedVariant {
        variant_role: variant_role.to_string(),
        wechat_rel_path: rel_path.to_string(),
        sha256,
        cas_rel_path,
        mime_type: mime_type.to_string(),
        byte_size,
        newly_archived,
    })
}

fn infer_raw_extension(file_path: &Path, data: &[u8]) -> String {
    if let Some(ext) = file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "dat")
    {
        return ext;
    }
    let img_ty = detect_image_type(data);
    if img_ty != ImageType::Unknown {
        return img_ty.ext().to_string();
    }
    if data.len() >= 8 && &data[4..8] == b"ftyp" {
        return "mp4".to_string();
    }
    if data.starts_with(b"%PDF-") {
        return "pdf".to_string();
    }
    if data.starts_with(b"\x02#!SILK_V3") || data.starts_with(b"#!SILK_V3") {
        return "silk".to_string();
    }
    "bin".to_string()
}

fn mime_for_ext(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "tif" | "tiff" => "image/tiff",
        "bmp" => "image/bmp",
        "wxgf" => "image/wxgf",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "silk" => "audio/silk",
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

#[derive(Debug, Clone)]
enum DiscoveredSource {
    DatImage,
    RecDatAuto,
    RawFile,
}

#[derive(Debug, Clone)]
struct DiscoveredCandidate {
    abs_path: PathBuf,
    rel_path: String,
    media_kind: &'static str,
    variant_role: &'static str,
    talker_md5: Option<String>,
    byte_size: u64,
    source: DiscoveredSource,
}

/// Discover and archive media variants under a WeChat 4.2.1 account directory into `MediaCas`.
///
/// Scans:
/// - `msg/attach/<md5>/<YYYY-MM>/Img/` (`_t.dat` -> `"thumb"`, `<hash>.dat` -> `"original"`)
/// - `msg/attach/<md5>/<YYYY-MM>/Rec/<rec>/Img|Dat` (extensionless forwarded-record media)
/// - `msg/video/` (`_thumb.jpg` -> `"poster"`, `.mp4` -> `"original"`)
pub fn discover_attach_variants(
    account_root: &Path,
    policy: ArchivePolicy,
    opts: &DatDecryptOptions,
    cas: &MediaCas,
    limit: usize,
) -> Result<Vec<ArchivedVariant>, CollectorError> {
    if matches!(policy, ArchivePolicy::IndexOnly) || limit == 0 {
        return Ok(Vec::new());
    }

    let mut candidates = Vec::new();
    let attach_root = account_root.join("msg/attach");
    if attach_root.is_dir() {
        collect_attach_candidates(account_root, &attach_root, &mut candidates)?;
    }

    let video_root = account_root.join("msg/video");
    if video_root.is_dir() {
        collect_video_candidates(account_root, &video_root, 0, &mut candidates)?;
    }

    candidates.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let mut archived = Vec::new();
    for cand in candidates {
        if archived.len() >= limit {
            break;
        }
        if !policy.should_archive(
            cand.media_kind,
            cand.variant_role,
            cand.byte_size,
            cand.talker_md5.as_deref(),
            false,
        ) {
            continue;
        }

        let res = match cand.source {
            DiscoveredSource::DatImage => archive_dat_image(
                &cand.abs_path,
                &cand.rel_path,
                cand.variant_role,
                opts,
                cas,
            ),
            DiscoveredSource::RecDatAuto => {
                match archive_dat_image(&cand.abs_path, &cand.rel_path, cand.variant_role, opts, cas)
                {
                    Ok(v) => Ok(v),
                    Err(CollectorError::MediaKeyMissing(_)) | Err(CollectorError::InvalidMedia(_)) => {
                        archive_raw_file(&cand.abs_path, &cand.rel_path, cand.variant_role, cas)
                    }
                    Err(e) => Err(e),
                }
            }
            DiscoveredSource::RawFile => {
                archive_raw_file(&cand.abs_path, &cand.rel_path, cand.variant_role, cas)
            }
        };

        match res {
            Ok(variant) => archived.push(variant),
            Err(CollectorError::MediaKeyMissing(_)) | Err(CollectorError::InvalidMedia(_)) => {
                // Skip individual unreadable/unkeyed media files without aborting the entire sweep.
                continue;
            }
            Err(e) => return Err(e),
        }
    }

    Ok(archived)
}

fn collect_attach_candidates(
    account_root: &Path,
    attach_root: &Path,
    out: &mut Vec<DiscoveredCandidate>,
) -> Result<(), CollectorError> {
    for talker_entry in read_sorted_entries(attach_root)? {
        if !talker_entry.file_type()?.is_dir() {
            continue;
        }
        let talker_md5 = talker_entry.file_name().to_string_lossy().into_owned();
        for month_entry in read_sorted_entries(&talker_entry.path())? {
            if !month_entry.file_type()?.is_dir() {
                continue;
            }
            let month_dir = month_entry.path();

            // Standard images: msg/attach/<md5>/<YYYY-MM>/Img/
            let img_dir = month_dir.join("Img");
            if img_dir.is_dir() {
                for file_entry in read_sorted_entries(&img_dir)? {
                    if !file_entry.file_type()?.is_file() {
                        continue;
                    }
                    let name = file_entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') || !name.ends_with(".dat") {
                        continue;
                    }
                    let variant_role = if name.ends_with("_t.dat") {
                        "thumb"
                    } else {
                        "original"
                    };
                    let byte_size = file_entry.metadata()?.len();
                    let abs_path = file_entry.path();
                    let rel_path = normalized_rel_path(account_root, &abs_path);
                    out.push(DiscoveredCandidate {
                        abs_path,
                        rel_path,
                        media_kind: "image",
                        variant_role,
                        talker_md5: Some(talker_md5.clone()),
                        byte_size,
                        source: DiscoveredSource::DatImage,
                    });
                }
            }

            // Forwarded-record nested media: msg/attach/<md5>/<YYYY-MM>/Rec/<rec>/{Img|Dat}/
            let rec_root = month_dir.join("Rec");
            if rec_root.is_dir() {
                for rec_entry in read_sorted_entries(&rec_root)? {
                    if !rec_entry.file_type()?.is_dir() {
                        continue;
                    }
                    let rec_dir = rec_entry.path();

                    let rec_img = rec_dir.join("Img");
                    if rec_img.is_dir() {
                        for file_entry in read_sorted_entries(&rec_img)? {
                            if !file_entry.file_type()?.is_file() {
                                continue;
                            }
                            let name = file_entry.file_name().to_string_lossy().into_owned();
                            if name.starts_with('.') {
                                continue;
                            }
                            let variant_role = if name.ends_with("_t") || name.ends_with("_t.dat") {
                                "thumb"
                            } else {
                                "original"
                            };
                            let byte_size = file_entry.metadata()?.len();
                            let abs_path = file_entry.path();
                            let rel_path = normalized_rel_path(account_root, &abs_path);
                            out.push(DiscoveredCandidate {
                                abs_path,
                                rel_path,
                                media_kind: "image",
                                variant_role,
                                talker_md5: Some(talker_md5.clone()),
                                byte_size,
                                source: DiscoveredSource::DatImage,
                            });
                        }
                    }

                    let rec_dat = rec_dir.join("Dat");
                    if rec_dat.is_dir() {
                        for file_entry in read_sorted_entries(&rec_dat)? {
                            if !file_entry.file_type()?.is_file() {
                                continue;
                            }
                            let name = file_entry.file_name().to_string_lossy().into_owned();
                            if name.starts_with('.') {
                                continue;
                            }
                            let variant_role = if name.ends_with("_t") || name.ends_with("_t.dat") {
                                "thumb"
                            } else {
                                "original"
                            };
                            let byte_size = file_entry.metadata()?.len();
                            let abs_path = file_entry.path();
                            let rel_path = normalized_rel_path(account_root, &abs_path);
                            out.push(DiscoveredCandidate {
                                abs_path,
                                rel_path,
                                media_kind: "file",
                                variant_role,
                                talker_md5: Some(talker_md5.clone()),
                                byte_size,
                                source: DiscoveredSource::RecDatAuto,
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn collect_video_candidates(
    account_root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<DiscoveredCandidate>,
) -> Result<(), CollectorError> {
    if depth > 4 {
        return Ok(());
    }
    for entry in read_sorted_entries(dir)? {
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_video_candidates(account_root, &entry.path(), depth + 1, out)?;
        } else if ft.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            let variant_role = if lower.ends_with("_thumb.jpg")
                || lower.ends_with("_thumb.jpeg")
                || lower.ends_with("_thumb.png")
            {
                "poster"
            } else if lower.ends_with(".mp4") || lower.ends_with(".mov") {
                "original"
            } else {
                continue;
            };
            let byte_size = entry.metadata()?.len();
            let abs_path = entry.path();
            let rel_path = normalized_rel_path(account_root, &abs_path);
            out.push(DiscoveredCandidate {
                abs_path,
                rel_path,
                media_kind: "video",
                variant_role,
                talker_md5: None,
                byte_size,
                source: DiscoveredSource::RawFile,
            });
        }
    }
    Ok(())
}

fn read_sorted_entries(dir: &Path) -> Result<Vec<fs::DirEntry>, CollectorError> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    Ok(entries)
}

fn normalized_rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

// ---------------------------------------------------------------------------
// 3. Offline Multimodal Enrichers (OCR & Whisper ASR)
// ---------------------------------------------------------------------------

/// Offline multimodal enricher producing `MediaEnrichmentEnvelope` records keyed by `blob_sha256`.
pub trait MediaEnricher: Send + Sync {
    fn enrich(
        &self,
        account_wxid: &str,
        blob_sha256: &str,
        media_path: &Path,
    ) -> Result<Option<MediaEnrichmentEnvelope>, CollectorError>;
}

/// Native zero-dependency macOS Vision OCR enricher (`VNRecognizeTextRequest`, `.accurate`,
/// `zh-Hans`, `zh-Hant`, `en-US`) invoked via `/usr/bin/swift`.
///
/// Returns `Ok(None)` on non-macOS targets.
#[derive(Debug, Clone)]
pub struct MacOsVisionOcrEnricher {
    pub swift_bin: String,
    pub model_version: String,
}

impl Default for MacOsVisionOcrEnricher {
    fn default() -> Self {
        Self {
            swift_bin: "/usr/bin/swift".to_string(),
            model_version: "macos-vision-accurate-v1".to_string(),
        }
    }
}

impl MediaEnricher for MacOsVisionOcrEnricher {
    #[cfg(target_os = "macos")]
    fn enrich(
        &self,
        account_wxid: &str,
        blob_sha256: &str,
        media_path: &Path,
    ) -> Result<Option<MediaEnrichmentEnvelope>, CollectorError> {
        use std::io::Write;

        let mut script = tempfile::Builder::new()
            .prefix("wx-vision-ocr-")
            .suffix(".swift")
            .tempfile()?;
        script.write_all(MACOS_VISION_OCR_SWIFT.as_bytes())?;
        script.flush()?;

        let output = match Command::new(&self.swift_bin)
            .arg(script.path())
            .arg(media_path)
            .output()
        {
            Ok(out) => out,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(CollectorError::Io(e)),
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(CollectorError::InvalidMedia(format!(
                "macos Vision OCR failed ({}): {}",
                output.status,
                stderr.trim()
            )));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_ocr_output(
            account_wxid,
            blob_sha256,
            &self.model_version,
            stdout.trim(),
        )
    }

    #[cfg(not(target_os = "macos"))]
    fn enrich(
        &self,
        _account_wxid: &str,
        _blob_sha256: &str,
        _media_path: &Path,
    ) -> Result<Option<MediaEnrichmentEnvelope>, CollectorError> {
        Ok(None)
    }
}

/// Configurable external CLI OCR enricher for Linux ONNX / RapidOCR or other offline OCR binaries.
///
/// Any argument containing `{path}` has `{path}` replaced with `media_path`; otherwise `media_path`
/// is appended as the final argument. Returns `Ok(None)` gracefully when the binary is not installed.
#[derive(Debug, Clone)]
pub struct ExternalCliOcrEnricher {
    pub program: String,
    pub args: Vec<String>,
    pub model_version: String,
}

impl ExternalCliOcrEnricher {
    pub fn new(
        program: impl Into<String>,
        args: Vec<String>,
        model_version: impl Into<String>,
    ) -> Self {
        Self {
            program: program.into(),
            args,
            model_version: model_version.into(),
        }
    }

    /// Default Linux ONNX RapidOCR CLI invocation.
    pub fn rapidocr_default() -> Self {
        Self {
            program: "rapidocr_onnxruntime".to_string(),
            args: vec!["--image".to_string(), "{path}".to_string()],
            model_version: "rapidocr-onnx-v1".to_string(),
        }
    }
}

impl MediaEnricher for ExternalCliOcrEnricher {
    fn enrich(
        &self,
        account_wxid: &str,
        blob_sha256: &str,
        media_path: &Path,
    ) -> Result<Option<MediaEnrichmentEnvelope>, CollectorError> {
        let path_str = media_path.to_string_lossy();
        let mut substituted = false;
        let mut cmd = Command::new(&self.program);
        for arg in &self.args {
            if arg.contains("{path}") {
                cmd.arg(arg.replace("{path}", &path_str));
                substituted = true;
            } else {
                cmd.arg(arg);
            }
        }
        if !substituted {
            cmd.arg(media_path);
        }

        let output = match cmd.output() {
            Ok(out) => out,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(CollectorError::Io(e)),
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(CollectorError::InvalidMedia(format!(
                "external OCR '{}' failed ({}): {}",
                self.program,
                output.status,
                stderr.trim()
            )));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_ocr_output(
            account_wxid,
            blob_sha256,
            &self.model_version,
            stdout.trim(),
        )
    }
}

fn parse_ocr_output(
    account_wxid: &str,
    blob_sha256: &str,
    model_version: &str,
    raw: &str,
) -> Result<Option<MediaEnrichmentEnvelope>, CollectorError> {
    if raw.is_empty() {
        return Ok(None);
    }

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
        if let Some(obj) = val.as_object() {
            if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Ok(None);
                }
                let confidence = obj.get("confidence").and_then(|v| v.as_f64());
                let segments_json = obj
                    .get("segments")
                    .filter(|v| !v.is_null())
                    .map(|v| v.to_string());
                return Ok(Some(MediaEnrichmentEnvelope {
                    account_wxid: account_wxid.to_string(),
                    blob_sha256: blob_sha256.to_string(),
                    kind: "ocr".to_string(),
                    model_version: model_version.to_string(),
                    text_content: trimmed.to_string(),
                    segments_json,
                    confidence,
                }));
            }
        }
    }

    Ok(Some(MediaEnrichmentEnvelope {
        account_wxid: account_wxid.to_string(),
        blob_sha256: blob_sha256.to_string(),
        kind: "ocr".to_string(),
        model_version: model_version.to_string(),
        text_content: raw.to_string(),
        segments_json: None,
        confidence: None,
    }))
}

/// Offline Whisper CLI voice transcription enricher (`whisper-cli` + optional `ffmpeg` 16 kHz WAV
/// transcoding). Gracefully returns `Ok(None)` if `whisper-cli` (or `ffmpeg` when needed) is not
/// installed on `PATH`.
#[derive(Debug, Clone)]
pub struct WhisperCliAsrEnricher {
    pub whisper_bin: String,
    pub ffmpeg_bin: String,
    pub model_path: Option<PathBuf>,
    pub language: String,
    pub model_version: String,
}

impl Default for WhisperCliAsrEnricher {
    fn default() -> Self {
        Self {
            whisper_bin: "whisper-cli".to_string(),
            ffmpeg_bin: "ffmpeg".to_string(),
            model_path: None,
            language: "auto".to_string(),
            model_version: "whisper-cli-v1".to_string(),
        }
    }
}

impl MediaEnricher for WhisperCliAsrEnricher {
    fn enrich(
        &self,
        account_wxid: &str,
        blob_sha256: &str,
        media_path: &Path,
    ) -> Result<Option<MediaEnrichmentEnvelope>, CollectorError> {
        if !binary_is_available(&self.whisper_bin) {
            return Ok(None);
        }

        let tmp_dir = tempfile::tempdir()?;
        let is_wav = media_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("wav"));

        let wav_path = if is_wav {
            media_path.to_path_buf()
        } else {
            if !binary_is_available(&self.ffmpeg_bin) {
                return Ok(None);
            }
            let target = tmp_dir.path().join("input_16k.wav");
            let ff_out = match Command::new(&self.ffmpeg_bin)
                .args(["-y", "-loglevel", "error", "-i"])
                .arg(media_path)
                .args(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
                .arg(&target)
                .output()
            {
                Ok(out) => out,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(CollectorError::Io(e)),
            };
            if !ff_out.status.success() {
                let stderr = String::from_utf8_lossy(&ff_out.stderr);
                return Err(CollectorError::InvalidMedia(format!(
                    "ffmpeg transcode failed ({}): {}",
                    ff_out.status,
                    stderr.trim()
                )));
            }
            target
        };

        let out_prefix = tmp_dir.path().join("transcript");
        let mut cmd = Command::new(&self.whisper_bin);
        if let Some(ref model) = self.model_path {
            cmd.arg("-m").arg(model);
        }
        cmd.arg("-l")
            .arg(&self.language)
            .arg("-oj")
            .arg("-of")
            .arg(&out_prefix)
            .arg("-f")
            .arg(&wav_path);

        let output = match cmd.output() {
            Ok(out) => out,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(CollectorError::Io(e)),
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(CollectorError::InvalidMedia(format!(
                "whisper-cli failed ({}): {}",
                output.status,
                stderr.trim()
            )));
        }

        let json_file = out_prefix.with_extension("json");
        if json_file.is_file() {
            let raw_json = fs::read_to_string(&json_file)?;
            if let Some(env) = parse_whisper_json(
                account_wxid,
                blob_sha256,
                &self.model_version,
                &raw_json,
            ) {
                return Ok(Some(env));
            }
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if let Some(env) = parse_whisper_json(
            account_wxid,
            blob_sha256,
            &self.model_version,
            trimmed,
        ) {
            return Ok(Some(env));
        }

        Ok(Some(MediaEnrichmentEnvelope {
            account_wxid: account_wxid.to_string(),
            blob_sha256: blob_sha256.to_string(),
            kind: "asr_whisper".to_string(),
            model_version: self.model_version.clone(),
            text_content: trimmed.to_string(),
            segments_json: None,
            confidence: None,
        }))
    }
}

fn parse_whisper_json(
    account_wxid: &str,
    blob_sha256: &str,
    model_version: &str,
    raw: &str,
) -> Option<MediaEnrichmentEnvelope> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;

    if let Some(items) = obj.get("transcription").and_then(|v| v.as_array()) {
        let mut lines = Vec::new();
        let mut segments = Vec::new();
        for item in items {
            let text = item
                .get("text")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                continue;
            }
            lines.push(text.to_string());
            let start_ms = item
                .get("offsets")
                .and_then(|o| o.get("from"))
                .and_then(|v| v.as_i64());
            let end_ms = item
                .get("offsets")
                .and_then(|o| o.get("to"))
                .and_then(|v| v.as_i64());
            segments.push(serde_json::json!({
                "text": text,
                "start_ms": start_ms,
                "end_ms": end_ms,
            }));
        }
        if lines.is_empty() {
            return None;
        }
        return Some(MediaEnrichmentEnvelope {
            account_wxid: account_wxid.to_string(),
            blob_sha256: blob_sha256.to_string(),
            kind: "asr_whisper".to_string(),
            model_version: model_version.to_string(),
            text_content: lines.join("\n"),
            segments_json: Some(serde_json::Value::Array(segments).to_string()),
            confidence: None,
        });
    }

    if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        let segments_json = obj
            .get("segments")
            .filter(|v| !v.is_null())
            .map(|v| v.to_string());
        let confidence = obj.get("confidence").and_then(|v| v.as_f64());
        return Some(MediaEnrichmentEnvelope {
            account_wxid: account_wxid.to_string(),
            blob_sha256: blob_sha256.to_string(),
            kind: "asr_whisper".to_string(),
            model_version: model_version.to_string(),
            text_content: trimmed.to_string(),
            segments_json,
            confidence,
        });
    }

    None
}

fn binary_is_available(program: &str) -> bool {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return p.is_file();
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(program).is_file())
}

/// Convert a `MediaEnrichmentEnvelope` into an idempotent `NewEvidenceEvent` for `evidence.db`.
pub fn build_enrichment_event(
    env: &MediaEnrichmentEnvelope,
    device_id: &str,
    observed_at: i64,
) -> Result<NewEvidenceEvent, CollectorError> {
    let raw_payload = serde_json::to_vec(env)
        .map_err(|e| CollectorError::InvalidMedia(format!("serialize media_enrichment: {e}")))?;
    Ok(NewEvidenceEvent {
        event_kind: EvidenceEventKind::MediaEnrichment,
        natural_key: env.evidence_natural_key(),
        source_device: Some(device_id.to_string()),
        observed_at,
        raw_payload,
    })
}

// ---------------------------------------------------------------------------
// 4. Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_info_proto_extracts_image_and_video_md5() {
        let img_md5 = "0123456789abcdef0123456789abcdef";
        let vid_md5 = "fedcba9876543210fedcba9876543210";

        let msg = PackedInfoProto {
            image: Some(PackedImageInfoProto {
                md5: Some(img_md5.to_ascii_uppercase().into_bytes()),
            }),
            video: Some(PackedVideoInfoProto {
                md5: Some(vid_md5.as_bytes().to_vec()),
            }),
        };
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();

        let (got_img, got_vid) = extract_md5_from_packed_info_proto(&buf);
        assert_eq!(got_img.as_deref(), Some(img_md5));
        assert_eq!(got_vid.as_deref(), Some(vid_md5));

        // Corrupt or empty payloads degrade gracefully without panicking.
        assert_eq!(extract_md5_from_packed_info_proto(&[]), (None, None));
        assert_eq!(
            extract_md5_from_packed_info_proto(&[0xFF, 0xFF, 0xFF]),
            (None, None)
        );
    }

    #[test]
    fn message_resource_info_extracts_marked_and_fallback_md5() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE MessageResourceInfo (
                message_local_id INTEGER PRIMARY KEY,
                packed_info BLOB
            );",
        )
        .unwrap();

        let marked_md5 = "aaaaaaaaaaaaaaaa1111111111111111";
        let mut marked_blob = b"\x08\x01noise".to_vec();
        marked_blob.extend_from_slice(RESOURCE_MD5_MARKER);
        marked_blob.extend_from_slice(marked_md5.as_bytes());
        marked_blob.extend_from_slice(b"\x18\x02");

        let fallback_md5 = "bbbbbbbbbbbbbbbb2222222222222222";
        let mut fallback_blob = b"prefix\x00".to_vec();
        fallback_blob.extend_from_slice(fallback_md5.as_bytes());
        fallback_blob.extend_from_slice(b"\x00suffix");

        conn.execute(
            "INSERT INTO MessageResourceInfo (message_local_id, packed_info) VALUES (?1, ?2)",
            params![101_i64, marked_blob],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO MessageResourceInfo (message_local_id, packed_info) VALUES (?1, ?2)",
            params![102_i64, fallback_blob],
        )
        .unwrap();

        assert_eq!(
            extract_md5_from_resource_db(&conn, 101).unwrap().as_deref(),
            Some(marked_md5)
        );
        assert_eq!(
            extract_md5_from_resource_db(&conn, 102).unwrap().as_deref(),
            Some(fallback_md5)
        );
        assert_eq!(extract_md5_from_resource_db(&conn, 999).unwrap(), None);
    }

    #[test]
    fn voice_info_extracts_silk_blob() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE VoiceInfo (
                chat_name_id INTEGER,
                svr_id INTEGER,
                voice_data BLOB
            );",
        )
        .unwrap();

        let silk_bytes = b"\x02#!SILK_V3\x10\x20\x30\x40".to_vec();
        conn.execute(
            "INSERT INTO VoiceInfo (chat_name_id, svr_id, voice_data) VALUES (1, 987654321, ?1)",
            params![silk_bytes],
        )
        .unwrap();

        let extracted = extract_voice_from_media_db(&conn, "987654321")
            .unwrap()
            .expect("expected SILK payload");
        assert_eq!(extracted, silk_bytes);
        assert_eq!(extract_voice_from_media_db(&conn, "111111").unwrap(), None);
    }

    #[test]
    fn hardlink_v4_sorts_hd_dat_before_standard_and_thumb() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE dir2id (username TEXT);
             INSERT INTO dir2id (rowid, username) VALUES (1, 'talkermd5abc');
             INSERT INTO dir2id (rowid, username) VALUES (2, '2026-03');
             CREATE TABLE image_hardlink_info_v4 (
                md5 TEXT,
                file_name TEXT,
                file_size INTEGER,
                modify_time INTEGER,
                dir1 INTEGER,
                dir2 INTEGER
             );",
        )
        .unwrap();

        let key = "deadbeefdeadbeefdeadbeefdeadbeef";
        conn.execute(
            "INSERT INTO image_hardlink_info_v4 VALUES (?1, 'pic_t.dat', 4096, 1700000001, 1, 2)",
            params![key],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO image_hardlink_info_v4 VALUES (?1, 'pic.dat', 120000, 1700000002, 1, 2)",
            params![key],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO image_hardlink_info_v4 VALUES (?1, 'pic_h.dat', 950000, 1700000003, 1, 2)",
            params![key],
        )
        .unwrap();

        let entries = query_hardlink_entries(&conn, "image", key).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].file_name, "pic_h.dat");
        assert_eq!(
            entries[0].rel_path,
            "msg/attach/talkermd5abc/2026-03/Img/pic_h.dat"
        );
        assert_eq!(entries[1].file_name, "pic.dat");
        assert_eq!(entries[2].file_name, "pic_t.dat");
    }

    #[test]
    fn discover_attach_variants_respects_selective_vs_full_policy() {
        let root = tempfile::tempdir().unwrap();
        let cas_dir = tempfile::tempdir().unwrap();
        let cas = MediaCas::new(cas_dir.path().to_path_buf());

        let talker_md5 = "11112222333344445555666677778888";
        let img_dir = root.path().join(format!("msg/attach/{talker_md5}/2026-03/Img"));
        let rec_img_dir = root
            .path()
            .join(format!("msg/attach/{talker_md5}/2026-03/Rec/rec001/Img"));
        let rec_dat_dir = root
            .path()
            .join(format!("msg/attach/{talker_md5}/2026-03/Rec/rec001/Dat"));
        let video_dir = root.path().join("msg/video/2026-03");
        fs::create_dir_all(&img_dir).unwrap();
        fs::create_dir_all(&rec_img_dir).unwrap();
        fs::create_dir_all(&rec_dat_dir).unwrap();
        fs::create_dir_all(&video_dir).unwrap();

        let xor_encode = |plain: &[u8], k: u8| -> Vec<u8> { plain.iter().map(|b| b ^ k).collect() };

        // 1. Standard XOR .dat thumbnail and original
        let thumb_jpg = [0xFF, 0xD8, 0xFF, 0xE0, 0x01, 0x02, 0xFF, 0xD9];
        let orig_jpg = [0xFF, 0xD8, 0xFF, 0xE0, 0x99, 0x88, 0x77, 0xFF, 0xD9];
        fs::write(img_dir.join("abc_t.dat"), xor_encode(&thumb_jpg, 0x5A)).unwrap();
        fs::write(img_dir.join("abc.dat"), xor_encode(&orig_jpg, 0x5A)).unwrap();

        // 2. Extensionless Rec/Img thumbnail & original + Rec/Dat small attachment
        let rec_thumb_png = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x11];
        let rec_orig_png = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x22, 0x33];
        fs::write(rec_img_dir.join("0_t"), xor_encode(&rec_thumb_png, 0x3C)).unwrap();
        fs::write(rec_img_dir.join("0"), xor_encode(&rec_orig_png, 0x3C)).unwrap();
        fs::write(rec_dat_dir.join("1"), b"%PDF-1.4\nreceipt\n").unwrap();

        // 3. Video poster + original MP4
        let poster_jpg = [0xFF, 0xD8, 0xFF, 0xE1, 0xAA, 0xBB, 0xFF, 0xD9];
        let video_mp4 = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom";
        fs::write(video_dir.join("clip_thumb.jpg"), poster_jpg).unwrap();
        fs::write(video_dir.join("clip.mp4"), video_mp4).unwrap();

        let opts = DatDecryptOptions::default();

        // IndexOnly archives nothing.
        let none = discover_attach_variants(root.path(), ArchivePolicy::IndexOnly, &opts, &cas, 100)
            .unwrap();
        assert!(none.is_empty());

        // SelectiveArchive archives thumbs, video posters, and small Rec/Dat docs; skips full
        // originals and MP4 video payloads.
        let selective =
            discover_attach_variants(root.path(), ArchivePolicy::default(), &opts, &cas, 100)
                .unwrap();
        let sel_paths: Vec<&str> = selective
            .iter()
            .map(|v| v.wechat_rel_path.as_str())
            .collect();
        assert_eq!(selective.len(), 4);
        assert!(sel_paths.contains(&"msg/attach/11112222333344445555666677778888/2026-03/Img/abc_t.dat"));
        assert!(sel_paths.contains(&"msg/attach/11112222333344445555666677778888/2026-03/Rec/rec001/Img/0_t"));
        assert!(sel_paths.contains(&"msg/attach/11112222333344445555666677778888/2026-03/Rec/rec001/Dat/1"));
        assert!(sel_paths.contains(&"msg/video/2026-03/clip_thumb.jpg"));

        for v in &selective {
            assert!(v.newly_archived);
            assert!(cas.exists(&v.cas_rel_path));
        }

        // Verify decoded bytes in CAS for XOR thumbnail and Rec/ extensionless PNG.
        let img_thumb = selective
            .iter()
            .find(|v| v.wechat_rel_path.ends_with("abc_t.dat"))
            .unwrap();
        assert_eq!(img_thumb.variant_role, "thumb");
        assert_eq!(img_thumb.mime_type, "image/jpeg");
        assert_eq!(fs::read(cas.abs_path(&img_thumb.cas_rel_path)).unwrap(), thumb_jpg);

        let rec_thumb = selective
            .iter()
            .find(|v| v.wechat_rel_path.ends_with("Rec/rec001/Img/0_t"))
            .unwrap();
        assert_eq!(rec_thumb.variant_role, "thumb");
        assert_eq!(rec_thumb.mime_type, "image/png");
        assert_eq!(fs::read(cas.abs_path(&rec_thumb.cas_rel_path)).unwrap(), rec_thumb_png);

        let poster = selective
            .iter()
            .find(|v| v.wechat_rel_path.ends_with("clip_thumb.jpg"))
            .unwrap();
        assert_eq!(poster.variant_role, "poster");
        assert_eq!(poster.mime_type, "image/jpeg");

        // FullArchive archives all 7 variants; previously stored ones deduplicate in CAS.
        let full =
            discover_attach_variants(root.path(), ArchivePolicy::FullArchive, &opts, &cas, 100)
                .unwrap();
        assert_eq!(full.len(), 7);
        assert_eq!(full.iter().filter(|v| v.newly_archived).count(), 3);
        let mp4 = full
            .iter()
            .find(|v| v.wechat_rel_path.ends_with("clip.mp4"))
            .unwrap();
        assert_eq!(mp4.variant_role, "original");
        assert_eq!(mp4.mime_type, "video/mp4");
        assert!(cas.exists(&mp4.cas_rel_path));
    }

    #[test]
    fn archive_dat_image_unpacks_embedded_jpg_from_wxgf() {
        let dir = tempfile::tempdir().unwrap();
        let cas = MediaCas::new(dir.path().join("cas"));

        let embedded_jpg = [0xFF, 0xD8, 0xFF, 0xE0, 0x12, 0x34, 0xFF, 0xD9];
        let mut wxgf = b"wxgf\x00\x01\x02\x03".to_vec();
        wxgf.extend_from_slice(&embedded_jpg);
        let xor_wxgf: Vec<u8> = wxgf.iter().map(|b| b ^ 0x42).collect();

        let dat_path = dir.path().join("sample.dat");
        fs::write(&dat_path, &xor_wxgf).unwrap();

        let archived = archive_dat_image(
            &dat_path,
            "msg/attach/x/2026-03/Img/sample.dat",
            "original",
            &DatDecryptOptions::default(),
            &cas,
        )
        .unwrap();

        assert_eq!(archived.mime_type, "image/jpeg");
        assert!(archived.cas_rel_path.ends_with(".jpg"));
        assert_eq!(fs::read(cas.abs_path(&archived.cas_rel_path)).unwrap(), embedded_jpg);
    }

    #[test]
    fn enrichers_gracefully_skip_missing_binaries_and_build_evidence_event() {
        let dir = tempfile::tempdir().unwrap();
        let fake_media = dir.path().join("voice.wav");
        fs::write(&fake_media, b"RIFF0000WAVE").unwrap();

        let ocr = ExternalCliOcrEnricher::new(
            "nonexistent-wx-db-ocr-bin-xyz",
            vec!["{path}".to_string()],
            "test-ocr-v1",
        );
        assert!(ocr.enrich("wxid_owner", "aa".repeat(32).as_str(), &fake_media).unwrap().is_none());

        let whisper = WhisperCliAsrEnricher {
            whisper_bin: "nonexistent-wx-db-whisper-bin-xyz".to_string(),
            ..Default::default()
        };
        assert!(whisper
            .enrich("wxid_owner", "bb".repeat(32).as_str(), &fake_media)
            .unwrap()
            .is_none());

        let env = MediaEnrichmentEnvelope {
            account_wxid: "wxid_owner".to_string(),
            blob_sha256: "ab".repeat(32),
            kind: "ocr".to_string(),
            model_version: "macos-vision-accurate-v1".to_string(),
            text_content: "Starbucks Receipt CNY 32.00".to_string(),
            segments_json: Some(r#"[{"text":"Starbucks Receipt CNY 32.00","confidence":0.99}]"#.to_string()),
            confidence: Some(0.99),
        };
        let ev = build_enrichment_event(&env, "dev-mac-1", 1_700_000_000).unwrap();
        assert_eq!(ev.event_kind, EvidenceEventKind::MediaEnrichment);
        assert_eq!(ev.natural_key, env.evidence_natural_key());
        assert_eq!(ev.source_device.as_deref(), Some("dev-mac-1"));
        assert_eq!(ev.observed_at, 1_700_000_000);
        let decoded: MediaEnrichmentEnvelope = serde_json::from_slice(&ev.raw_payload).unwrap();
        assert_eq!(decoded, env);
    }
}
