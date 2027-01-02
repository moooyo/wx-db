//! Shared WeChat message, XML, protobuf, SQLite metadata, and media-path normalization helpers
//! used by incremental macOS (`extract.rs`), real-time WAL (`realtime.rs`), and iOS (`ios.rs`)
//! collectors.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{Cursor, Read},
    path::{Component, Path, PathBuf},
};

use anyhow::{ensure, Result};
use md5::{Digest as _, Md5};
use quick_xml::{events::Event, Reader};
use rusqlite::{Connection, OptionalExtension};
use wx_protocol::{
    push::extract_push_articles, rich, ArticleInput, AttachmentInput, IngestRecord, MessageInput,
};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
/// Hard cap for decompressed WeChat message text / XML / plist blobs (16 MiB).
pub(crate) const MAX_ZSTD_MESSAGE_DECOMPRESS_BYTES: usize = 16 * 1024 * 1024;
/// Hard cap for decompressed WCDB Zstd dictionary blobs (32 MiB).
pub(crate) const MAX_ZSTD_DICT_DECOMPRESS_BYTES: usize = 32 * 1024 * 1024;
/// Hard cap for in-memory image/media blob reads (64 MiB).
pub(crate) const MAX_MEDIA_INMEM_BYTES: usize = 64 * 1024 * 1024;
const LARGE_FILE_STABILITY_BYTES: u64 = 1024 * 1024;
const FILE_STABILITY_RECENCY_SECS: u64 = 2;

/// Unified raw macOS message row shared by snapshot (`extract.rs`) and realtime (`realtime.rs`).
pub(crate) struct RawMsgRow {
    pub local_id: i64,
    pub sort_seq: i64,
    pub server_id: i64,
    pub local_type: i64,
    pub create_time: i64,
    pub content_raw: String,
    pub packed_info: Option<Vec<u8>>,
    pub status: i64,
    pub real_sender_id: Option<i64>,
}

impl RawMsgRow {
    pub fn msg_type(&self) -> i64 {
        self.local_type & 0xFFFF_FFFF
    }

    pub fn sub_type(&self) -> i64 {
        (self.local_type >> 32) & 0xFFFF_FFFF
    }
}

/// Platform-specific sender resolution inputs for [`normalize_wechat_message`].
pub(crate) enum SenderHint<'a> {
    MacOs {
        status: i64,
        real_sender_name: Option<&'a str>,
    },
    Ios {
        outgoing: bool,
    },
}

/// Inputs to [`normalize_wechat_message`].
pub(crate) struct NormalizeMessageInput<'a> {
    pub room_id: &'a str,
    pub self_wxid: &'a str,
    pub source_key: String,
    pub local_id: i64,
    pub server_id: i64,
    pub sort_seq: i64,
    pub create_time: i64,
    pub msg_type: i64,
    pub sub_type: i64,
    pub is_biz: bool,
    pub content_raw: &'a str,
    pub sender_hint: SenderHint<'a>,
    pub emoticon_captions: &'a HashMap<String, String>,
    pub raw_source_tag: Option<&'a str>,
}

/// Context passed to the platform-specific attachment resolver callback inside
/// [`normalize_wechat_message`].
pub(crate) struct AttachmentResolveCtx<'a> {
    pub msg_key: &'a str,
    pub source_key: &'a str,
    pub body_raw: &'a str,
    pub file_title: Option<&'a str>,
}

/// Normalized output returned by [`normalize_wechat_message`].
pub(crate) struct NormalizedMessage {
    pub message: MessageInput,
    /// Deferred official-account / shared articles to emit AFTER `message`.
    pub articles: Vec<ArticleInput>,
    /// Message content with any chatroom `sender:\n` prefix stripped.
    pub body_raw: String,
}

/// Shared WeChat message normalizer used by `extract.rs`, `realtime.rs`, and `ios.rs`.
///
/// Handles sender/outgoing resolution (including the `@chatroom` / `@im.chatroom` video
/// `fromusername` fixup), key derivation, recall detection, file/quote/forward/article/rich-text
/// normalization, and platform-specific attachment resolution via `resolve_attachments`.
pub(crate) fn normalize_wechat_message<F>(
    input: NormalizeMessageInput<'_>,
    resolve_attachments: F,
) -> Result<NormalizedMessage>
where
    F: FnOnce(&AttachmentResolveCtx<'_>, &mut Vec<AttachmentInput>) -> Result<()>,
{
    let room_id = input.room_id;
    let self_wxid = input.self_wxid;
    let msg_type = input.msg_type;
    let sub_type = input.sub_type;
    let is_group = is_chatroom(room_id);

    let (mut sender, mut outgoing, body_raw) = match input.sender_hint {
        SenderHint::MacOs {
            status,
            real_sender_name,
        } => {
            if let Some(real_name) = real_sender_name {
                let is_self = !self_wxid.is_empty() && real_name == self_wxid;
                let body = if is_group && !is_self {
                    if let Some(stripped) =
                        input.content_raw.strip_prefix(&format!("{real_name}:\n"))
                    {
                        stripped.to_string()
                    } else {
                        split_group_sender(room_id, input.content_raw, status).1
                    }
                } else {
                    input.content_raw.to_string()
                };
                (real_name.to_string(), is_self, body)
            } else if status == 2 && !self_wxid.is_empty() {
                (self_wxid.to_string(), true, input.content_raw.to_string())
            } else {
                let (fallback_sender, body) =
                    split_group_sender(room_id, input.content_raw, status);
                let is_self = !self_wxid.is_empty() && fallback_sender == self_wxid;
                (fallback_sender, is_self, body)
            }
        }
        SenderHint::Ios { outgoing } => {
            if outgoing {
                (self_wxid.to_string(), true, input.content_raw.to_string())
            } else if is_group {
                if let Some((s, rest)) = input.content_raw.split_once(":\n") {
                    if !s.is_empty() && !s.contains('<') && s.len() < 128 {
                        (s.to_string(), false, rest.to_string())
                    } else {
                        (room_id.to_string(), false, input.content_raw.to_string())
                    }
                } else {
                    (room_id.to_string(), false, input.content_raw.to_string())
                }
            } else {
                (room_id.to_string(), false, input.content_raw.to_string())
            }
        }
    };

    // Older chatroom video messages (including `@im.chatroom`) sometimes store the chatroom ID as
    // sender while carrying the true sender in `<videomsg fromusername="..." />`.
    if is_group && sender == room_id && msg_type == 43 {
        if let Some(from_u) = rich::extract_xml_attr(&body_raw, "fromusername") {
            if !is_chatroom(&from_u) {
                outgoing = !self_wxid.is_empty() && from_u == self_wxid;
                sender = from_u;
            }
        }
    }

    let msg_key = if input.server_id > 0 {
        format!("srv:{room_id}:{}", input.server_id)
    } else {
        format!("loc:{}", input.source_key)
    };

    let recall_target_server_id = if matches!(msg_type, 10000 | 10002) {
        extract_recall_newmsgid(&body_raw)
    } else {
        None
    };
    let recalled = matches!(msg_type, 10000 | 10002)
        && recall_target_server_id
            .is_some_and(|target| input.server_id <= 0 || target == input.server_id);

    let mut clean_text = if matches!(msg_type, 3 | 34 | 43) {
        String::new()
    } else {
        body_raw.clone()
    };
    let mut reply_to_key = None;
    let mut forwarded_json = None;
    let mut articles = Vec::new();
    let file_title = if msg_type == 49 && sub_type == 6 {
        extract_appmsg_title(&body_raw)
    } else {
        None
    };

    if msg_type == 49 {
        if sub_type == 6 {
            if let Some(ref t) = file_title {
                clean_text = t.clone();
            }
        } else if sub_type == 57 {
            if let Some((title, refer_srv)) = rich::extract_quote_fields(&body_raw) {
                clean_text = title;
                if let Some(svrid) = refer_srv {
                    reply_to_key = Some(format!("srv:{room_id}:{svrid}"));
                }
            }
        } else if sub_type == 19 {
            let (title, items) = rich::extract_forwarded_record(&body_raw);
            if let Some(t) = title {
                clean_text = t;
            }
            if !items.is_empty() {
                forwarded_json = Some(serde_json::to_string(&items)?);
            }
        }

        if input.is_biz || sub_type == 5 {
            for item in extract_push_articles(&body_raw) {
                articles.push(ArticleInput {
                    canonical_key: item.canonical_key,
                    publisher_id: room_id.to_string(),
                    publisher_name: None,
                    title: item.title,
                    author: item.author,
                    published_ts: item.pub_time.or(Some(input.create_time)),
                    canonical_url: item.fetch_url,
                    capture_state: "pending".into(),
                    html_sha256: None,
                    body_text: String::new(),
                    assets: BTreeMap::new(),
                    force: false,
                    ref_msg_key: Some(msg_key.clone()),
                    ref_item_index: item.item_index,
                });
            }
        }
    }

    if !(msg_type == 49 && matches!(sub_type, 6 | 19 | 57)) {
        let parsed = rich::parse_rich_message(msg_type, sub_type, &body_raw, input.emoticon_captions);
        if let Some(readable) = parsed.readable_text {
            clean_text = readable;
        }
    }

    let mut attachments = Vec::new();
    let ctx = AttachmentResolveCtx {
        msg_key: &msg_key,
        source_key: &input.source_key,
        body_raw: &body_raw,
        file_title: file_title.as_deref(),
    };
    resolve_attachments(&ctx, &mut attachments)?;

    let raw_json = if let Some(src) = input.raw_source_tag {
        serde_json::json!({
            "source": src,
            "local_id": input.local_id,
            "server_id": input.server_id,
            "msg_type": msg_type,
            "sub_type": sub_type,
            "content": body_raw,
        })
        .to_string()
    } else {
        serde_json::json!({
            "local_id": input.local_id,
            "server_id": input.server_id,
            "msg_type": msg_type,
            "sub_type": sub_type,
            "content": body_raw,
        })
        .to_string()
    };

    Ok(NormalizedMessage {
        message: MessageInput {
            msg_key,
            source_key: Some(input.source_key),
            room_id: room_id.to_string(),
            sender,
            server_id: (input.server_id > 0).then_some(input.server_id),
            msg_type,
            sub_type,
            sent_ts: input.create_time,
            sort_seq: input.sort_seq,
            outgoing,
            recalled,
            text: clean_text,
            reply_to_key,
            forwarded_json,
            recall_target_server_id,
            raw_json,
            attachments,
        },
        articles,
        body_raw,
    })
}

/// Build the idempotent placeholder `IngestRecord::Message` used to upgrade an existing message's
/// attachment (`none`/`thumb` -> `thumb`/`original`) without overwriting message metadata.
pub(crate) fn build_media_upgrade_message(
    msg_key: String,
    source_key: Option<String>,
    room_id: String,
    server_id: Option<i64>,
    msg_type: i64,
    sub_type: i64,
    attachment: AttachmentInput,
) -> IngestRecord {
    IngestRecord::Message(MessageInput {
        msg_key,
        source_key,
        room_id,
        sender: String::new(),
        server_id,
        msg_type,
        sub_type,
        sent_ts: 0,
        sort_seq: 0,
        outgoing: false,
        recalled: false,
        text: String::new(),
        reply_to_key: None,
        forwarded_json: None,
        recall_target_server_id: None,
        raw_json: "{}".into(),
        attachments: vec![attachment],
    })
}

/// Basic ISO BMFF / MP4 box integrity check: rejects truncated mid-download `.mp4` files where a
/// top-level box extends beyond EOF or no `moov`/`moof` metadata box is present yet.
pub(crate) fn is_complete_mp4(bytes: &[u8]) -> bool {
    if bytes.len() < 24 {
        return false;
    }
    let mut offset = 0usize;
    let mut saw_ftyp = false;
    let mut saw_movie = false;
    let mut boxes = 0usize;
    while offset + 8 <= bytes.len() {
        boxes += 1;
        if boxes > 1024 {
            break;
        }
        let size32 = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as u64;
        let kind = &bytes[offset + 4..offset + 8];
        let (box_len, hdr_len) = if size32 == 0 {
            ((bytes.len() - offset) as u64, 8usize)
        } else if size32 == 1 {
            if offset + 16 > bytes.len() {
                return false;
            }
            let size64 = u64::from_be_bytes(bytes[offset + 8..offset + 16].try_into().unwrap());
            (size64, 16usize)
        } else {
            (size32, 8usize)
        };
        if box_len < hdr_len as u64 {
            return false;
        }
        let Some(next) = (offset as u64).checked_add(box_len) else {
            return false;
        };
        if next > bytes.len() as u64 {
            return false;
        }
        if kind == b"ftyp" {
            saw_ftyp = true;
        } else if kind == b"moov" || kind == b"moof" {
            saw_movie = true;
        }
        offset = next as usize;
    }
    saw_ftyp && saw_movie && offset == bytes.len()
}

/// Rejects 0-byte files, temporary download extensions, and large (>1 MiB) files modified within
/// the last 2 seconds so mid-download chat files are deferred instead of being archived truncated.
pub(crate) fn is_file_stable_for_ingest(path: &Path) -> bool {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if fname.ends_with(".downloading")
        || fname.ends_with(".tmp")
        || fname.ends_with(".part")
        || fname.ends_with(".crdownload")
    {
        return false;
    }
    let Ok(md) = fs::symlink_metadata(path) else {
        return false;
    };
    if md.file_type().is_symlink() || !md.file_type().is_file() {
        return false;
    }
    if md.len() == 0 {
        return false;
    }
    if md.len() >= LARGE_FILE_STABILITY_BYTES {
        if let Ok(modified) = md.modified() {
            if let Ok(age) = std::time::SystemTime::now().duration_since(modified) {
                if age.as_secs() < FILE_STABILITY_RECENCY_SECS {
                    return false;
                }
            }
        }
    }
    true
}

pub(crate) fn classify_contact_kind(username: &str) -> &'static str {
    if username.ends_with("@chatroom") || username.ends_with("@im.chatroom") {
        "group"
    } else if username.starts_with("gh_") {
        "biz"
    } else if matches!(username, "notifymessage" | "weixin" | "fmessage") {
        "service"
    } else {
        "person"
    }
}

pub(crate) fn is_chatroom(room_id: &str) -> bool {
    room_id.ends_with("@chatroom") || room_id.ends_with("@im.chatroom")
}

pub(crate) fn split_group_sender(room_id: &str, content: &str, status: i64) -> (String, String) {
    if is_chatroom(room_id) && status != 2 {
        if let Some(idx) = content.find(":\n") {
            let candidate = &content[..idx];
            if !candidate.is_empty() && candidate.len() <= 64 && !candidate.contains(' ') {
                return (candidate.to_string(), content[idx + 2..].to_string());
            }
        }
    }
    (room_id.to_string(), content.to_string())
}

/// Read at most `max_bytes` from `reader`, returning an error cleanly if the stream yields
/// more than `max_bytes` bytes (preventing decompression-bomb OOM).
pub(crate) fn read_bounded<R: Read>(reader: R, max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut limited = reader.take((max_bytes as u64).saturating_add(1));
    limited.read_to_end(&mut out)?;
    ensure!(
        out.len() <= max_bytes,
        "decompressed payload exceeds limit of {} bytes",
        max_bytes
    );
    Ok(out)
}

/// Decompress a Zstd stream with a hard output byte cap and bounded decoder window.
pub(crate) fn zstd_decompress_bounded(input: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let mut dec = zstd::stream::Decoder::new(Cursor::new(input))?;
    let window_log = if max_bytes > 16 * 1024 * 1024 { 25 } else { 24 };
    dec.window_log_max(window_log)?;
    read_bounded(dec, max_bytes)
}

/// Returns `true` iff `seg` is a single safe normal path component with no path separators,
/// parent-dir (`..`), current-dir (`.`), root/prefix components, or NUL bytes.
pub(crate) fn is_safe_single_path_component(seg: &str) -> bool {
    if seg.is_empty() || seg.contains('\0') || seg.contains('/') || seg.contains('\\') {
        return false;
    }
    let mut comps = Path::new(seg).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// Validates that `candidate` stays strictly beneath `root` using only `Component::Normal`
/// relative components and traverses no symlinks along any existing prefix inside `root`.
/// If `candidate` already exists, its canonical path must stay inside canonicalized `root`.
pub(crate) fn path_stays_within_root(root: &Path, candidate: &Path) -> bool {
    if root.as_os_str().is_empty() || candidate.as_os_str().is_empty() {
        return false;
    }
    let canonical_root_opt = fs::canonicalize(root).ok();
    let Some(rel) = candidate.strip_prefix(root).ok().or_else(|| {
        canonical_root_opt
            .as_deref()
            .and_then(|cr| candidate.strip_prefix(cr).ok())
    }) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    let mut normal_segments = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                if seg.to_string_lossy().contains('\0') {
                    return false;
                }
                normal_segments.push(seg);
            }
            _ => return false,
        }
    }
    if normal_segments.is_empty() {
        return false;
    }

    let Some(canonical_root) = canonical_root_opt else {
        // Root does not exist on disk yet; lexical containment with purely Normal components
        // has already been verified above.
        return true;
    };

    let mut cur = canonical_root.clone();
    let mut all_exist = true;
    for seg in &normal_segments {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                all_exist = false;
                break;
            }
            Err(_) => return false,
        }
    }

    if all_exist {
        match fs::canonicalize(&cur) {
            Ok(canonical_target) => {
                canonical_target != canonical_root && canonical_target.starts_with(&canonical_root)
            }
            Err(_) => false,
        }
    } else {
        true
    }
}

/// Resolves an existing regular (non-symlink) file strictly inside `root`, returning its
/// canonical path or `None` if missing, a symlink, or escaping `root`.
pub(crate) fn resolve_existing_file_within_root(root: &Path, candidate: &Path) -> Option<PathBuf> {
    if !path_stays_within_root(root, candidate) {
        return None;
    }
    let canonical_root = fs::canonicalize(root).ok()?;
    let rel = candidate
        .strip_prefix(root)
        .ok()
        .or_else(|| candidate.strip_prefix(&canonical_root).ok())?;
    let target = canonical_root.join(rel);
    let meta = fs::symlink_metadata(&target).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let canonical_target = fs::canonicalize(&target).ok()?;
    if canonical_target == canonical_root || !canonical_target.starts_with(&canonical_root) {
        return None;
    }
    Some(canonical_target)
}

pub(crate) fn decode_content_bytes(b: &[u8], is_zstd: bool) -> Result<String> {
    if is_zstd || b.starts_with(&ZSTD_MAGIC) {
        let dec = zstd_decompress_bounded(b, MAX_ZSTD_MESSAGE_DECOMPRESS_BYTES)?;
        Ok(String::from_utf8_lossy(&dec).into_owned())
    } else {
        Ok(String::from_utf8_lossy(b).into_owned())
    }
}

/// Format `YYYY-MM` candidates covering any timezone offset (-12h to +14h) at month boundaries
/// without adding a chrono dependency.
pub(crate) fn candidate_months(create_ts: i64, now_ts: i64) -> Vec<String> {
    let mut out = Vec::new();
    for ts in [
        create_ts,
        create_ts.saturating_add(86_400),
        create_ts.saturating_sub(86_400),
        now_ts,
        now_ts.saturating_add(86_400),
        now_ts.saturating_sub(86_400),
    ] {
        if ts <= 0 {
            continue;
        }
        let ym = unix_ts_to_yyyy_mm(ts);
        if !out.contains(&ym) {
            out.push(ym);
        }
    }
    out
}

/// Howard Hinnant civil-from-days conversion (`YYYY-MM`).
pub(crate) fn unix_ts_to_yyyy_mm(ts: i64) -> String {
    let z = ts.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}")
}

/// Targeted O(1) lookup for a downloaded chat file under `msg/file/{YYYY-MM,}/<filename>`.
pub(crate) fn find_chat_file_targeted(
    wechat_dir: &Path,
    filename: &str,
    create_time: i64,
    now_secs: i64,
) -> Option<PathBuf> {
    if !is_safe_single_path_component(filename) {
        return None;
    }
    for ym in candidate_months(create_time, now_secs) {
        let p = wechat_dir.join("msg/file").join(ym).join(filename);
        if let Some(safe) = resolve_existing_file_within_root(wechat_dir, &p) {
            return Some(safe);
        }
    }
    let direct = wechat_dir.join("msg/file").join(filename);
    resolve_existing_file_within_root(wechat_dir, &direct)
}

pub(crate) fn extract_recall_newmsgid(xml: &str) -> Option<i64> {
    if !xml.contains("revokemsg") && !xml.contains("newmsgid") {
        return None;
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut in_tag = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().as_ref().eq_ignore_ascii_case(b"newmsgid") => {
                in_tag = true;
            }
            Ok(Event::Text(t)) if in_tag => {
                if let Ok(v) = t.unescape() {
                    if let Ok(id) = v.trim().parse::<i64>() {
                        if id > 0 {
                            return Some(id);
                        }
                    }
                }
            }
            Ok(Event::CData(c)) if in_tag => {
                if let Ok(v) = std::str::from_utf8(c.as_ref()) {
                    if let Ok(id) = v.trim().parse::<i64>() {
                        if id > 0 {
                            return Some(id);
                        }
                    }
                }
            }
            Ok(Event::End(e)) if e.name().as_ref().eq_ignore_ascii_case(b"newmsgid") => {
                in_tag = false;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

pub(crate) fn media_quality_rank(q: &str) -> u8 {
    match q {
        "original" => 2,
        "thumb" => 1,
        _ => 0,
    }
}

pub(crate) fn best_available_quality_for_role(paths: &[PathBuf], role: &str) -> u8 {
    let mut best = 0u8;
    for p in paths {
        let Ok(md) = fs::symlink_metadata(p) else {
            continue;
        };
        if md.file_type().is_symlink() || !md.file_type().is_file() {
            continue;
        }
        let fname_lower = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_thumb = fname_lower.ends_with("_t.dat")
            || fname_lower.ends_with("_b.dat")
            || fname_lower.ends_with("_thumb.jpg")
            || (role == "video"
                && (fname_lower.ends_with(".jpg")
                    || fname_lower.ends_with(".jpeg")
                    || fname_lower.ends_with(".png")
                    || fname_lower.ends_with(".dat")));
        if is_thumb {
            best = best.max(1);
        } else {
            return 2;
        }
    }
    best
}

/// Build exact O(1) candidate media paths for an image or video without scanning `msg/`.
pub(crate) fn targeted_media_candidates(
    wechat_dir: &Path,
    room_md5: &str,
    create_time: i64,
    now_secs: i64,
    role: &str,
    md5: &str,
    extra_paths: &[PathBuf],
) -> Vec<PathBuf> {
    let key = md5.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |p: PathBuf| {
        if path_stays_within_root(wechat_dir, &p) && seen.insert(p.clone()) {
            out.push(p);
        }
    };

    for p in extra_paths {
        push(p.clone());
    }

    if !is_safe_single_path_component(&key) {
        return out;
    }

    let months = candidate_months(create_time, now_secs);
    if role == "image" {
        if !is_safe_single_path_component(room_md5) {
            return out;
        }
        for ym in &months {
            let img_dir = wechat_dir
                .join("msg/attach")
                .join(room_md5)
                .join(ym)
                .join("Img");
            push(img_dir.join(format!("{key}_h.dat")));
            push(img_dir.join(format!("{key}.dat")));
            push(img_dir.join(format!("{key}_t.dat")));
            push(img_dir.join(format!("{key}_b.dat")));
        }
    } else {
        for ym in &months {
            let vid_dir = wechat_dir.join("msg/video").join(ym);
            push(vid_dir.join(format!("{key}.mp4")));
            push(vid_dir.join(format!("{key}_raw.mp4")));
            push(vid_dir.join(format!("{key}_thumb.jpg")));
            push(vid_dir.join(format!("{key}.jpg")));
        }
    }
    out
}

/// Extract 32-char lowercase media MD5 from `packed_info_data` protobuf (`image`: 3->4, `video`: 4->8)
/// or embedded `\x12\x22\x0a\x20` + 32-hex ASCII marker.
pub(crate) fn extract_media_md5_from_packed(buf: &[u8], msg_type: i64) -> Option<String> {
    let (outer_tag, inner_tag) = if msg_type == 3 { (3, 4) } else { (4, 8) };
    for (f, w) in proto_fields(buf) {
        if f == outer_tag {
            if let ProtoVal::Bytes(sub) = w {
                for (sf, sw) in proto_fields(sub) {
                    if sf == inner_tag {
                        if let ProtoVal::Bytes(b) = sw {
                            if b.len() == 32 && b.iter().all(|c| c.is_ascii_hexdigit()) {
                                return Some(String::from_utf8_lossy(b).to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
        }
    }
    const MARKER: &[u8; 4] = b"\x12\x22\x0a\x20";
    if let Some(pos) = buf.windows(4).position(|w| w == MARKER) {
        let start = pos + 4;
        if buf.len() >= start + 32 {
            let cand = &buf[start..start + 32];
            if cand.iter().all(|c| c.is_ascii_hexdigit()) {
                return Some(String::from_utf8_lossy(cand).to_ascii_lowercase());
            }
        }
    }
    None
}

/// Extract `md5="..."` or `newmd5="..."` 32-hex attribute from WeChat image/video XML.
pub(crate) fn extract_xml_attr_md5(xml: &str) -> Option<String> {
    for attr in ["md5", "newmd5", "rawmd5"] {
        if let Some(val) = rich::extract_xml_attr(xml, attr) {
            if val.len() == 32 && val.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(val.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Extract direct `<appmsg><title>...</title>` (supporting both escaped text and CDATA) for file
/// attachments (`sub_type = 6`).
pub(crate) fn extract_appmsg_title(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut depth = 0usize;
    let mut appmsg_depth: Option<usize> = None;
    let mut in_title = false;
    let mut out = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                if e.name().as_ref().eq_ignore_ascii_case(b"appmsg") && appmsg_depth.is_none() {
                    appmsg_depth = Some(depth);
                } else if appmsg_depth == Some(depth - 1)
                    && e.name().as_ref().eq_ignore_ascii_case(b"title")
                {
                    in_title = true;
                }
            }
            Ok(Event::Text(t)) if in_title => {
                if let Ok(v) = t.unescape() {
                    out.push_str(&v);
                }
            }
            Ok(Event::CData(c)) if in_title => {
                out.push_str(&String::from_utf8_lossy(c.as_ref()));
            }
            Ok(Event::End(e)) => {
                if in_title && e.name().as_ref().eq_ignore_ascii_case(b"title") {
                    let s = out.trim().to_string();
                    return (!s.is_empty()).then_some(s);
                }
                if appmsg_depth == Some(depth) {
                    break;
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

pub(crate) fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

pub(crate) fn column_exists(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        if r.get::<_, String>(1)?.eq_ignore_ascii_case(col) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) enum ProtoVal<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

pub(crate) fn proto_fields(mut buf: &[u8]) -> Vec<(u32, ProtoVal<'_>)> {
    let mut out = Vec::new();
    while !buf.is_empty() {
        let Some((tag, rest)) = read_varint(buf) else {
            break;
        };
        buf = rest;
        let field = (tag >> 3) as u32;
        let wire_type = tag & 7;
        match wire_type {
            0 => {
                let Some((v, r)) = read_varint(buf) else {
                    break;
                };
                buf = r;
                out.push((field, ProtoVal::Varint(v)));
            }
            1 => {
                if buf.len() < 8 {
                    break;
                }
                buf = &buf[8..];
            }
            2 => {
                let Some((len, r)) = read_varint(buf) else {
                    break;
                };
                let len = len as usize;
                if r.len() < len {
                    break;
                }
                out.push((field, ProtoVal::Bytes(&r[..len])));
                buf = &r[len..];
            }
            5 => {
                if buf.len() < 4 {
                    break;
                }
                buf = &buf[4..];
            }
            _ => break,
        }
    }
    out
}

pub(crate) fn read_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for (i, &b) in buf.iter().enumerate() {
        if shift >= 64 {
            return None;
        }
        val |= u64::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Some((val, &buf[i + 1..]));
        }
        shift += 7;
    }
    None
}

pub(crate) fn resolve_room_id(table_name: &str, map: &HashMap<String, String>) -> String {
    let md5 = table_name
        .strip_prefix("Msg_")
        .unwrap_or(table_name)
        .to_ascii_lowercase();
    map.get(&md5)
        .cloned()
        .unwrap_or_else(|| format!("unknown:{md5}"))
}

pub fn md5_hex(s: &str) -> String {
    hex::encode(Md5::digest(s.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zstd_decompress_bounded_accepts_normal_and_rejects_bomb() -> Result<()> {
        let small = zstd::stream::encode_all(Cursor::new(b"hello wechat"), 1)?;
        assert_eq!(decode_content_bytes(&small, true)?, "hello wechat");
        assert_eq!(zstd_decompress_bounded(&small, 12)?, b"hello wechat");
        assert!(zstd_decompress_bounded(&small, 11).is_err());

        // 17 MiB of zeroes compresses to a few KiB, exceeding the 16 MiB message cap.
        let bomb_plain = vec![b'A'; MAX_ZSTD_MESSAGE_DECOMPRESS_BYTES + 1024];
        let bomb = zstd::stream::encode_all(Cursor::new(&bomb_plain), 1)?;
        assert!(bomb.len() < 32 * 1024);
        let err = decode_content_bytes(&bomb, true);
        assert!(err.is_err(), "oversized Zstd message bomb must be rejected");
        Ok(())
    }

    #[test]
    fn path_component_and_root_containment_reject_traversal() -> Result<()> {
        assert!(is_safe_single_path_component("2026-12"));
        assert!(is_safe_single_path_component("report.pdf"));
        assert!(!is_safe_single_path_component(""));
        assert!(!is_safe_single_path_component("."));
        assert!(!is_safe_single_path_component(".."));
        assert!(!is_safe_single_path_component("../secret"));
        assert!(!is_safe_single_path_component("/etc/passwd"));
        assert!(!is_safe_single_path_component("a/b"));
        assert!(!is_safe_single_path_component("a\\b"));
        assert!(!is_safe_single_path_component("bad\0name"));

        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("wechat");
        let inside = root.join("msg/file/2026-12/doc.pdf");
        fs::create_dir_all(inside.parent().unwrap())?;
        fs::write(&inside, b"ok")?;
        let outside = tmp.path().join("secret.txt");
        fs::write(&outside, b"top-secret")?;

        assert!(path_stays_within_root(&root, &inside));
        assert!(resolve_existing_file_within_root(&root, &inside).is_some());
        assert!(!path_stays_within_root(&root, &outside));
        assert!(!path_stays_within_root(&root, &root.join("../secret.txt")));
        assert!(find_chat_file_targeted(&root, "../secret.txt", 1_700_000_000, 1_700_000_000).is_none());
        assert!(find_chat_file_targeted(&root, "..", 1_700_000_000, 1_700_000_000).is_none());

        let bad_cands = targeted_media_candidates(
            &root,
            "../../outside",
            1_700_000_000,
            1_700_000_000,
            "image",
            "0123456789abcdef0123456789abcdef",
            &[outside.clone()],
        );
        assert!(bad_cands.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_file = root.join("msg/file/2026-12/escape.pdf");
            symlink(&outside, &link_file)?;
            assert!(!path_stays_within_root(&root, &link_file));
            assert!(resolve_existing_file_within_root(&root, &link_file).is_none());
            assert!(!is_file_stable_for_ingest(&link_file));
        }

        Ok(())
    }
}
