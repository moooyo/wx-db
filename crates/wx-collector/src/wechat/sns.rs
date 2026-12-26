//! WeChat Moments (`sns/sns.db` + `cache/*/Sns/` media) parser and extractor.
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::Result;
use md5::{Digest as _, Md5};
use quick_xml::{events::Event, Reader};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use wx_protocol::{
    now_ms, push::normalize_article_url, sha256_bytes, ArticleInput, IngestRecord, MomentInput,
};

use crate::wechat::{
    media::decode_dat,
    normalize::{table_exists, unix_ts_to_yyyy_mm},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MomentMedia {
    pub kind: String, // "image" | "video"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumb_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MomentLike {
    pub username: String,
    pub nickname: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MomentComment {
    pub username: String,
    pub nickname: String,
    pub content: String,
    pub ts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ref_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileMetaStamp {
    len: u64,
    mtime_ns: u128,
}

fn file_meta_stamp(fp: &Path) -> Option<FileMetaStamp> {
    let md = fs::metadata(fp).ok()?;
    let mtime_ns = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(FileMetaStamp {
        len: md.len(),
        mtime_ns,
    })
}

#[derive(Default)]
struct MonthSnsIndex {
    by_filename_md5: HashMap<String, PathBuf>,
    other_files: Vec<PathBuf>,
}

fn add_month_and_adjacent(ts: i64, out: &mut HashSet<String>) {
    if ts <= 0 {
        return;
    }
    let ym = unix_ts_to_yyyy_mm(ts);
    if let Some((y_str, m_str)) = ym.split_once('-') {
        if let (Ok(y), Ok(m)) = (y_str.parse::<i64>(), m_str.parse::<i64>()) {
            out.insert(ym);
            let (py, pm) = if m == 1 { (y - 1, 12) } else { (y, m - 1) };
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            out.insert(format!("{py:04}-{pm:02}"));
            out.insert(format!("{ny:04}-{nm:02}"));
            return;
        }
    }
    out.insert(ym);
}

/// Derive candidate `YYYY-MM` subdirectories under `cache/*/Sns/` from newly extracted Moments'
/// `posted_ts` values (plus adjacent months and the current month).
pub(crate) fn sns_candidate_months(
    posted_timestamps: impl IntoIterator<Item = i64>,
    now_secs: i64,
) -> HashSet<String> {
    let mut months = HashSet::new();
    for ts in posted_timestamps {
        add_month_and_adjacent(ts, &mut months);
    }
    add_month_and_adjacent(now_secs, &mut months);
    months
}

/// Lazy, month-scoped path index over `cache/*/Sns/` that reads, decodes, and MD5-hashes media
/// files strictly on demand for candidate months and caches `(len, mtime)` -> decoded MD5 in RAM.
pub struct SnsMediaCache {
    cache_root: PathBuf,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
    indexed_months: HashMap<String, MonthSnsIndex>,
    hashed_files: HashMap<PathBuf, (FileMetaStamp, Option<String>)>,
    #[cfg(test)]
    decode_calls: usize,
}

impl SnsMediaCache {
    /// Create a lazy index rooted at `<wechat_dir>/cache` without eagerly walking historical months.
    pub fn index(wechat_dir: &Path, v2_key: Option<[u8; 16]>, xor_tail: Option<u8>) -> Self {
        Self {
            cache_root: wechat_dir.join("cache"),
            v2_key,
            xor_tail,
            indexed_months: HashMap::new(),
            hashed_files: HashMap::new(),
            #[cfg(test)]
            decode_calls: 0,
        }
    }

    fn ensure_month_indexed(&mut self, ym: &str) {
        if self.indexed_months.contains_key(ym) {
            return;
        }
        let mut idx = MonthSnsIndex::default();
        let sns_dir = self.cache_root.join(ym).join("Sns");
        if sns_dir.is_dir() {
            let mut files = Vec::new();
            walk_files(&sns_dir, &mut files, 0);
            for fp in files {
                if let Some(stem_md5) = extract_filename_md5(&fp) {
                    if let Some(prev) = idx.by_filename_md5.insert(stem_md5, fp) {
                        idx.other_files.push(prev);
                    }
                } else {
                    idx.other_files.push(fp);
                }
            }
        }
        self.indexed_months.insert(ym.to_string(), idx);
    }

    fn target_months(&mut self, candidate_months: &HashSet<String>) -> Vec<String> {
        let mut months: Vec<String> = if !candidate_months.is_empty() {
            candidate_months.iter().cloned().collect()
        } else if let Ok(entries) = fs::read_dir(&self.cache_root) {
            entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        } else {
            Vec::new()
        };
        months.sort();
        for ym in &months {
            self.ensure_month_indexed(ym);
        }
        months
    }

    fn probe_file(
        &mut self,
        fp: &Path,
        needed_md5s: &HashSet<String>,
        resolved: &mut HashMap<String, String>,
        staged_blobs: &mut HashMap<String, Vec<u8>>,
    ) {
        let Some(stamp) = file_meta_stamp(fp) else {
            return;
        };
        if !(16..=64 * 1024 * 1024).contains(&stamp.len) {
            self.hashed_files.insert(fp.to_path_buf(), (stamp, None));
            return;
        }
        if let Some((cached_stamp, cached_md5)) = self.hashed_files.get(fp) {
            if *cached_stamp == stamp {
                let Some(md5) = cached_md5.as_deref() else {
                    return;
                };
                if !needed_md5s.contains(md5) || resolved.contains_key(md5) {
                    return;
                }
                let md5 = md5.to_string();
                #[cfg(test)]
                {
                    self.decode_calls += 1;
                }
                if let Some(bytes) = decode_sns_file_raw(fp, self.v2_key, self.xor_tail) {
                    let sha = sha256_bytes(&bytes);
                    staged_blobs.entry(sha.clone()).or_insert(bytes);
                    resolved.insert(md5, sha);
                }
                return;
            }
        }

        #[cfg(test)]
        {
            self.decode_calls += 1;
        }
        if let Some(bytes) = decode_sns_file_raw(fp, self.v2_key, self.xor_tail) {
            let actual_md5 = hex::encode(Md5::digest(&bytes));
            self.hashed_files
                .insert(fp.to_path_buf(), (stamp, Some(actual_md5.clone())));
            if needed_md5s.contains(&actual_md5) && !resolved.contains_key(&actual_md5) {
                let sha = sha256_bytes(&bytes);
                staged_blobs.entry(sha.clone()).or_insert(bytes);
                resolved.insert(actual_md5, sha);
            }
        } else {
            self.hashed_files.insert(fp.to_path_buf(), (stamp, None));
        }
    }

    /// Decode and stage ONLY the media files in `candidate_months` whose decoded MD5 matches
    /// `needed_md5s`. Returns a map of `md5 -> sha256`.
    pub fn resolve_needed(
        &mut self,
        needed_md5s: &HashSet<String>,
        candidate_months: &HashSet<String>,
        staged_blobs: &mut HashMap<String, Vec<u8>>,
    ) -> HashMap<String, String> {
        let mut resolved: HashMap<String, String> = HashMap::new();
        if needed_md5s.is_empty() {
            return resolved;
        }

        let months = self.target_months(candidate_months);
        let mut examined_paths: HashSet<PathBuf> = HashSet::new();

        // Fast pass: probe files whose filename stem already matches a needed MD5.
        let mut fast_paths: Vec<PathBuf> = Vec::new();
        for md5 in needed_md5s {
            for ym in &months {
                if let Some(fp) = self
                    .indexed_months
                    .get(ym)
                    .and_then(|idx| idx.by_filename_md5.get(md5))
                {
                    if examined_paths.insert(fp.clone()) {
                        fast_paths.push(fp.clone());
                    }
                }
            }
        }
        for fp in fast_paths {
            if resolved.len() >= needed_md5s.len() {
                return resolved;
            }
            self.probe_file(&fp, needed_md5s, &mut resolved, staged_blobs);
        }

        if resolved.len() >= needed_md5s.len() {
            return resolved;
        }

        // Streaming content-MD5 fallback strictly scoped to `candidate_months`:
        // decode one file at a time, cache `(path, len, mtime) -> md5`, and drop bytes immediately.
        let mut fallback_paths: Vec<PathBuf> = Vec::new();
        for ym in &months {
            if let Some(idx) = self.indexed_months.get(ym) {
                for fp in idx.other_files.iter().chain(idx.by_filename_md5.values()) {
                    if !examined_paths.contains(fp) {
                        fallback_paths.push(fp.clone());
                    }
                }
            }
        }
        for fp in fallback_paths {
            if resolved.len() >= needed_md5s.len() {
                break;
            }
            self.probe_file(&fp, needed_md5s, &mut resolved, staged_blobs);
        }

        resolved
    }
}

fn extract_filename_md5(path: &Path) -> Option<String> {
    let fname = path.file_name()?.to_str()?.to_ascii_lowercase();
    let stem = fname
        .strip_suffix("_t.dat")
        .or_else(|| fname.strip_suffix("_b.dat"))
        .or_else(|| fname.strip_suffix("_h.dat"))
        .or_else(|| fname.strip_suffix(".dat"))
        .or_else(|| fname.strip_suffix(".mp4"))
        .or_else(|| fname.strip_suffix(".jpg"))
        .or_else(|| fname.strip_suffix(".jpeg"))
        .or_else(|| fname.strip_suffix(".png"))
        .or_else(|| fname.strip_suffix(".webp"))
        .or_else(|| fname.strip_suffix(".gif"))
        .unwrap_or(&fname);
    if stem.len() == 32 && stem.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(stem.to_string())
    } else {
        None
    }
}

fn decode_sns_file_raw(
    fp: &Path,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
) -> Option<Vec<u8>> {
    let raw = fs::read(fp).ok()?;
    match decode_dat(&raw, v2_key, xor_tail) {
        Ok((dec, _)) => Some(dec),
        Err(_) if is_mp4_or_img(&raw) => Some(raw),
        Err(_) => None,
    }
}

fn compare_tid(a: &str, b: &str) -> Ordering {
    match (a.parse::<i128>(), b.parse::<i128>()) {
        (Ok(na), Ok(nb)) => na.cmp(&nb),
        _ => a.cmp(b),
    }
}

fn is_mp4_or_img(b: &[u8]) -> bool {
    (b.len() >= 12 && &b[4..8] == b"ftyp")
        || b.starts_with(&[0xFF, 0xD8, 0xFF])
        || b.starts_with(&[0x89, 0x50, 0x4E, 0x47])
        || b.starts_with(b"GIF8")
        || b.starts_with(b"RIFF")
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk_files(&p, out, depth + 1);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

/// Extract Moments incrementally directly from an already-open (including VFS read-only) `sns.db`
/// SQLite connection with zero temporary disk I/O and on-demand media decoding.
/// Parsed Moments rows extracted strictly from `sns.db` so the read-only VFS connection can be
/// closed before walking and decoding `cache/*/Sns` media files on disk.
#[derive(Debug, Default)]
pub struct RawMomentsBatch {
    pending_moments: Vec<(MomentInput, Vec<MomentMedia>)>,
    needed_md5s: HashSet<String>,
    media_posted_ts: Vec<i64>,
    max_tid: Option<String>,
}

impl RawMomentsBatch {
    pub fn has_media(&self) -> bool {
        !self.needed_md5s.is_empty()
    }
}

/// Phase 1: read and XML-parse incremental Moments rows from `sns.db` with zero disk media I/O.
pub fn read_moments_from_conn(
    conn: &Connection,
    last_tid: Option<&str>,
    since_ts: Option<i64>,
) -> Result<RawMomentsBatch> {
    if !table_exists(conn, "SnsTimeLine")? {
        return Ok(RawMomentsBatch {
            max_tid: last_tid.map(str::to_string),
            ..RawMomentsBatch::default()
        });
    }

    let mut stmt = conn.prepare("SELECT tid, user_name, content FROM SnsTimeLine")?;
    let mut rows = stmt.query([])?;
    let mut batch = RawMomentsBatch {
        max_tid: last_tid.map(str::to_string),
        ..RawMomentsBatch::default()
    };

    while let Some(r) = rows.next()? {
        let tid: String = match r.get_ref(0)? {
            rusqlite::types::ValueRef::Integer(n) => n.to_string(),
            rusqlite::types::ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
            _ => String::new(),
        };
        let author: String = r.get::<_, String>(1).unwrap_or_default();
        let xml: String = r.get::<_, String>(2).unwrap_or_default();
        if tid.is_empty() || xml.is_empty() {
            continue;
        }

        if batch
            .max_tid
            .as_deref()
            .is_none_or(|cur| compare_tid(&tid, cur) == Ordering::Greater)
        {
            batch.max_tid = Some(tid.clone());
        }

        if since_ts.is_none() {
            if let Some(prev) = last_tid {
                if compare_tid(&tid, prev) != Ordering::Greater {
                    continue;
                }
            }
        }

        let (parsed, media_list) = parse_sns_xml(&tid, &author, &xml);
        if let Some(since) = since_ts {
            if parsed.posted_ts > 0 && parsed.posted_ts < since {
                continue;
            }
        }
        let mut moment_has_md5 = false;
        for m in &media_list {
            if let Some(md5) = &m.md5 {
                batch.needed_md5s.insert(md5.clone());
                moment_has_md5 = true;
            }
        }
        if moment_has_md5 && parsed.posted_ts > 0 {
            batch.media_posted_ts.push(parsed.posted_ts);
        }
        batch.pending_moments.push((parsed, media_list));
    }

    Ok(batch)
}

/// Phase 2: resolve cached Moments media on disk and emit Moment + Article records without holding
/// any SQLite connection open.
pub fn resolve_and_emit_moments(
    batch: RawMomentsBatch,
    sns_cache: &mut SnsMediaCache,
    last_tid: &mut Option<String>,
    since_ts: Option<i64>,
    records: &mut Vec<IngestRecord>,
    staged_blobs: &mut HashMap<String, Vec<u8>>,
) -> usize {
    let candidate_months = sns_candidate_months(batch.media_posted_ts, now_ms() / 1000);
    let md5_to_sha = sns_cache.resolve_needed(&batch.needed_md5s, &candidate_months, staged_blobs);
    let mut count = 0usize;
    for (mut parsed, mut media_list) in batch.pending_moments {
        for m in &mut media_list {
            if let Some(md5) = &m.md5 {
                if let Some(sha) = md5_to_sha.get(md5) {
                    m.blob_sha256 = Some(sha.clone());
                }
            }
        }
        parsed.media_json = (!media_list.is_empty())
            .then(|| serde_json::to_string(&media_list).ok())
            .flatten();

        // If the Moment shares an official-account article URL, queue it for offline capture!
        if let Some(url) = parsed.link_url.as_deref() {
            if let Some((ckey, _canon, fetch_url)) = normalize_article_url(url) {
                if ckey.starts_with("mp:") {
                    records.push(IngestRecord::Article(ArticleInput {
                        canonical_key: ckey,
                        publisher_id: "moments".into(),
                        publisher_name: None,
                        title: parsed.link_title.clone(),
                        author: None,
                        published_ts: Some(parsed.posted_ts),
                        canonical_url: fetch_url,
                        capture_state: "pending".into(),
                        html_sha256: None,
                        body_text: String::new(),
                        assets: BTreeMap::new(),
                        force: false,
                        ref_msg_key: None,
                        ref_item_index: 0,
                    }));
                }
            }
        }

        records.push(IngestRecord::Moment(parsed));
        count += 1;
    }

    if since_ts.is_none() {
        *last_tid = batch.max_tid;
    }

    count
}

pub fn extract_moments_from_conn(
    conn: &Connection,
    sns_cache: &mut SnsMediaCache,
    last_tid: &mut Option<String>,
    since_ts: Option<i64>,
    records: &mut Vec<IngestRecord>,
    staged_blobs: &mut HashMap<String, Vec<u8>>,
) -> Result<usize> {
    let batch = read_moments_from_conn(conn, last_tid.as_deref(), since_ts)?;
    Ok(resolve_and_emit_moments(
        batch,
        sns_cache,
        last_tid,
        since_ts,
        records,
        staged_blobs,
    ))
}

fn parse_sns_xml(
    tid: &str,
    default_author: &str,
    xml: &str,
) -> (MomentInput, Vec<MomentMedia>) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<String> = Vec::new();
    let mut buf = Vec::new();

    let mut author = default_author.to_string();
    let mut posted_ts = 0i64;
    let mut text = String::new();
    let mut location: Option<String> = None;
    let mut link_title: Option<String> = None;
    let mut link_url: Option<String> = None;

    let mut media_list: Vec<MomentMedia> = Vec::new();
    let mut cur_media: Option<MomentMedia> = None;

    let mut likes: Vec<MomentLike> = Vec::new();
    let mut cur_like: Option<MomentLike> = None;

    let mut comments: Vec<MomentComment> = Vec::new();
    let mut cur_comment: Option<(MomentComment, bool)> = None; // (comment, deleted)

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                let tag_lc = tag.to_ascii_lowercase();
                if tag_lc == "location" {
                    let mut poi = String::new();
                    let mut city = String::new();
                    for a in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(a.key.as_ref());
                        let v = String::from_utf8_lossy(&a.value).trim().to_string();
                        if k.eq_ignore_ascii_case("poiName") {
                            poi = v;
                        } else if k.eq_ignore_ascii_case("city") {
                            city = v;
                        }
                    }
                    let loc = match (city.is_empty(), poi.is_empty()) {
                        (false, false) => format!("{city} · {poi}"),
                        (true, false) => poi,
                        (false, true) => city,
                        (true, true) => String::new(),
                    };
                    if !loc.is_empty() {
                        location = Some(loc);
                    }
                } else if tag_lc == "media" && stack.iter().any(|t| t == "medialist") {
                    cur_media = Some(MomentMedia {
                        kind: "image".into(),
                        blob_sha256: None,
                        url: None,
                        thumb_url: None,
                        md5: None,
                    });
                } else if (tag_lc == "url" || tag_lc == "thumb") && cur_media.is_some() {
                    if let Some(m) = cur_media.as_mut() {
                        for a in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(a.key.as_ref());
                            if k == "md5" || k == "videomd5" {
                                let v = String::from_utf8_lossy(&a.value).to_ascii_lowercase();
                                if v.len() == 32 && m.md5.is_none() {
                                    m.md5 = Some(v);
                                }
                            }
                        }
                    }
                } else if tag_lc == "user_comment" && stack.iter().any(|t| t == "comment_user_list")
                {
                    cur_comment = Some((
                        MomentComment {
                            username: String::new(),
                            nickname: String::new(),
                            content: String::new(),
                            ts: 0,
                            ref_id: None,
                        },
                        false,
                    ));
                } else if (tag_lc == "user_like" || tag_lc == "user_comment")
                    && stack.iter().any(|t| t == "like_user_list")
                {
                    cur_like = Some(MomentLike {
                        username: String::new(),
                        nickname: String::new(),
                    });
                }
                stack.push(tag_lc);
            }
            Ok(Event::Empty(e)) => {
                let tag_lc = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag_lc == "location" {
                    let mut poi = String::new();
                    let mut city = String::new();
                    for a in e.attributes().flatten() {
                        let k = String::from_utf8_lossy(a.key.as_ref());
                        let v = String::from_utf8_lossy(&a.value).trim().to_string();
                        if k.eq_ignore_ascii_case("poiName") {
                            poi = v;
                        } else if k.eq_ignore_ascii_case("city") {
                            city = v;
                        }
                    }
                    let loc = match (city.is_empty(), poi.is_empty()) {
                        (false, false) => format!("{city} · {poi}"),
                        (true, false) => poi,
                        (false, true) => city,
                        (true, true) => String::new(),
                    };
                    if !loc.is_empty() {
                        location = Some(loc);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag_lc = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag_lc == "media" {
                    if let Some(m) = cur_media.take() {
                        media_list.push(m);
                    }
                } else if tag_lc == "user_comment" && cur_comment.is_some() {
                    if let Some((c, deleted)) = cur_comment.take() {
                        if !deleted && !c.content.is_empty() {
                            comments.push(c);
                        }
                    }
                } else if (tag_lc == "user_like" || tag_lc == "user_comment") && cur_like.is_some()
                {
                    if let Some(l) = cur_like.take() {
                        if !l.username.is_empty() || !l.nickname.is_empty() {
                            likes.push(l);
                        }
                    }
                }
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    handle_sns_text(
                        &stack,
                        t.trim(),
                        &mut author,
                        &mut posted_ts,
                        &mut text,
                        &mut link_title,
                        &mut link_url,
                        cur_media.as_mut(),
                        cur_like.as_mut(),
                        cur_comment.as_mut(),
                    );
                }
            }
            Ok(Event::CData(e)) => {
                let s = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                handle_sns_text(
                    &stack,
                    &s,
                    &mut author,
                    &mut posted_ts,
                    &mut text,
                    &mut link_title,
                    &mut link_url,
                    cur_media.as_mut(),
                    cur_like.as_mut(),
                    cur_comment.as_mut(),
                );
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let likes_json = (!likes.is_empty())
        .then(|| serde_json::to_string(&likes).ok())
        .flatten();
    let comments_json = (!comments.is_empty())
        .then(|| serde_json::to_string(&comments).ok())
        .flatten();

    (
        MomentInput {
            tid: tid.to_string(),
            author,
            posted_ts,
            text,
            location,
            link_title,
            link_url,
            media_json: None,
            likes_json,
            comments_json,
            raw_xml: xml.to_string(),
        },
        media_list,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_sns_text(
    stack: &[String],
    val: &str,
    author: &mut String,
    posted_ts: &mut i64,
    text: &mut String,
    link_title: &mut Option<String>,
    link_url: &mut Option<String>,
    cur_media: Option<&mut MomentMedia>,
    cur_like: Option<&mut MomentLike>,
    cur_comment: Option<&mut (MomentComment, bool)>,
) {
    if val.is_empty() {
        return;
    }
    let Some(leaf) = stack.last().map(String::as_str) else {
        return;
    };
    if let Some((c, deleted)) = cur_comment {
        match leaf {
            "username" => c.username = val.to_string(),
            "nickname" => c.nickname = val.to_string(),
            "content" => c.content = val.to_string(),
            "create_time" => c.ts = val.parse().unwrap_or(0),
            "ref_comment_64id" | "ref_comment_id" if val != "0" => {
                c.ref_id = Some(val.to_string());
            }
            "b_deleted" if val == "1" => *deleted = true,
            _ => {}
        }
        return;
    }
    if let Some(l) = cur_like {
        match leaf {
            "username" => l.username = val.to_string(),
            "nickname" => l.nickname = val.to_string(),
            _ => {}
        }
        return;
    }
    if let Some(m) = cur_media {
        match leaf {
            "type" if val == "6" => m.kind = "video".into(),
            "url" if val.starts_with("http") => m.url = Some(val.to_string()),
            "thumb" if val.starts_with("http") => m.thumb_url = Some(val.to_string()),
            _ => {}
        }
        return;
    }

    match leaf {
        "username" if author.is_empty() => *author = val.to_string(),
        "createtime" if *posted_ts == 0 => *posted_ts = val.parse().unwrap_or(0),
        "contentdesc" if text.is_empty() => *text = val.to_string(),
        "title" if stack.iter().any(|t| t == "contentobject") && link_title.is_none() => {
            *link_title = Some(val.to_string());
        }
        "contenturl" if link_url.is_none() && val.starts_with("http") => {
            *link_url = Some(val.to_string());
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_jpeg(tag: &[u8]) -> Vec<u8> {
        let mut buf = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0, 1];
        buf.extend_from_slice(tag);
        buf.extend_from_slice(&[0xFF, 0xD9]);
        buf
    }

    #[test]
    fn resolve_needed_skips_unrelated_historical_months_and_caches_hashes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let wx_dir = tmp.path();

        // Recent month (2026-12) has a content-MD5-fallback file and an unrelated file.
        let recent_sns = wx_dir.join("cache/2026-12/Sns");
        fs::create_dir_all(&recent_sns)?;
        let recent_photo = sample_jpeg(b"recent-dec-2026-photo");
        let recent_md5 = hex::encode(Md5::digest(&recent_photo));
        let recent_path = recent_sns.join("opaque_name_1.dat");
        fs::write(&recent_path, &recent_photo)?;
        let other_recent = recent_sns.join("opaque_other.dat");
        fs::write(&other_recent, sample_jpeg(b"unrelated-recent-photo"))?;

        // Historical month (2022-01) holds a file whose MD5 matches `missing_hd_md5` — if the
        // fallback ever walked 2022-01, it would decode and match it!
        let old_sns = wx_dir.join("cache/2022-01/Sns");
        fs::create_dir_all(&old_sns)?;
        let old_photo = sample_jpeg(b"historical-2022-photo");
        let missing_hd_md5 = hex::encode(Md5::digest(&old_photo));
        let old_path = old_sns.join("opaque_old.dat");
        fs::write(&old_path, &old_photo)?;

        let mut cache = SnsMediaCache::index(wx_dir, None, None);
        // 2026-12-18 00:00:00 UTC -> 1797552000
        let dec_2026_ts = 1_797_552_000i64;
        let candidate_months = sns_candidate_months([dec_2026_ts], dec_2026_ts);
        assert!(candidate_months.contains("2026-12"));
        assert!(!candidate_months.contains("2022-01"));

        let needed: HashSet<String> = [recent_md5.clone(), missing_hd_md5.clone()].into();
        let mut staged = HashMap::new();
        let resolved = cache.resolve_needed(&needed, &candidate_months, &mut staged);

        assert!(resolved.contains_key(&recent_md5), "recent month photo must resolve");
        assert!(
            !resolved.contains_key(&missing_hd_md5),
            "historical 2022-01 directory must not be scanned for a 2026-12 Moment"
        );
        assert!(
            !cache.indexed_months.contains_key("2022-01"),
            "2022-01 must never be walked or indexed"
        );
        assert!(
            !cache.hashed_files.contains_key(&old_path),
            "files in 2022-01 must never be read or hashed"
        );
        let calls_after_first = cache.decode_calls;
        assert_eq!(calls_after_first, 2, "only the 2 files in 2026-12 should be decoded once");

        // Second tick with the still-missing HD photo MD5 must skip re-decoding unchanged files.
        let still_missing: HashSet<String> = [missing_hd_md5].into();
        let resolved2 = cache.resolve_needed(&still_missing, &candidate_months, &mut staged);
        assert!(resolved2.is_empty());
        assert_eq!(
            cache.decode_calls, calls_after_first,
            "unchanged non-matching files must not be re-read or re-hashed on subsequent ticks"
        );

        // Mutating a file invalidates its `(len, mtime)` stamp cache and triggers re-hash.
        let updated_photo = sample_jpeg(b"updated-longer-photo-payload-2026");
        let updated_md5 = hex::encode(Md5::digest(&updated_photo));
        fs::write(&other_recent, &updated_photo)?;
        let need_updated: HashSet<String> = [updated_md5.clone()].into();
        let resolved3 = cache.resolve_needed(&need_updated, &candidate_months, &mut staged);
        assert!(resolved3.contains_key(&updated_md5));
        assert_eq!(cache.decode_calls, calls_after_first + 1);
        Ok(())
    }
}
