//! WeChat Moments (`sns/sns.db` + `cache/*/Sns/` media) parser and extractor.
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::Path,
};

use anyhow::Result;
use md5::{Digest as _, Md5};
use quick_xml::{events::Event, Reader};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::{
    articles::push::normalize_article_url,
    db::{ArticleInput, IngestRecord, MomentInput},
    objects,
    wechat::media::decode_dat,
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

/// Index decoded local Moments cache (`cache/*/Sns/`) by MD5 of decoded bytes so matching
/// images/videos are archived straight into `objects/`.
pub fn index_sns_cache_by_md5(
    wechat_dir: &Path,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
) -> HashMap<String, (String, Vec<u8>)> {
    let mut by_md5 = HashMap::new();
    let cache_root = wechat_dir.join("cache");
    let Ok(months) = fs::read_dir(&cache_root) else {
        return by_md5;
    };
    let mut files = Vec::new();
    for m in months.flatten() {
        let sns_dir = m.path().join("Sns");
        if sns_dir.is_dir() {
            walk_files(&sns_dir, &mut files, 0);
        }
    }
    for fp in files {
        let Ok(raw) = fs::read(&fp) else {
            continue;
        };
        if raw.len() < 16 || raw.len() > 64 * 1024 * 1024 {
            continue;
        }
        let bytes = match decode_dat(&raw, v2_key, xor_tail) {
            Ok((dec, _)) => dec,
            Err(_) if is_mp4_or_img(&raw) => raw,
            Err(_) => continue,
        };
        let md5 = hex::encode(Md5::digest(&bytes));
        let sha = objects::sha256_bytes(&bytes);
        by_md5.entry(md5).or_insert((sha, bytes));
    }
    by_md5
}

fn is_mp4_or_img(b: &[u8]) -> bool {
    (b.len() >= 12 && &b[4..8] == b"ftyp")
        || b.starts_with(&[0xFF, 0xD8, 0xFF])
        || b.starts_with(&[0x89, 0x50, 0x4E, 0x47])
        || b.starts_with(b"GIF8")
        || b.starts_with(b"RIFF")
}

fn walk_files(dir: &Path, out: &mut Vec<std::path::PathBuf>, depth: usize) {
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

/// Extract all Moments from decrypted `sns.db` (`SnsTimeLine`), correlating cached local media
/// and forwarding any shared `mp.weixin.qq.com` links into the article solidification queue.
pub fn extract_moments(
    sns_plain_db: &Path,
    sns_cache: &HashMap<String, (String, Vec<u8>)>,
    records: &mut Vec<IngestRecord>,
    staged_blobs: &mut HashMap<String, Vec<u8>>,
) -> Result<usize> {
    let conn = Connection::open_with_flags(sns_plain_db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    extract_moments_from_conn(&conn, sns_cache, records, staged_blobs)
}

/// Extract all Moments directly from an already-open (including in-memory deserialized) `sns.db`
/// SQLite connection with zero temporary disk I/O.
pub fn extract_moments_from_conn(
    conn: &Connection,
    sns_cache: &HashMap<String, (String, Vec<u8>)>,
    records: &mut Vec<IngestRecord>,
    staged_blobs: &mut HashMap<String, Vec<u8>>,
) -> Result<usize> {
    let has_tbl: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='SnsTimeLine'",
            [],
            |r| r.get(0),
        )
        .ok();
    if has_tbl.is_none() {
        return Ok(0);
    }

    let mut stmt = conn.prepare("SELECT tid, user_name, content FROM SnsTimeLine")?;
    let mut rows = stmt.query([])?;
    let mut count = 0usize;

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

        let parsed = parse_sns_xml(&tid, &author, &xml, sns_cache, staged_blobs);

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

    Ok(count)
}

fn parse_sns_xml(
    tid: &str,
    default_author: &str,
    xml: &str,
    sns_cache: &HashMap<String, (String, Vec<u8>)>,
    staged_blobs: &mut HashMap<String, Vec<u8>>,
) -> MomentInput {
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
                    if let Some(mut m) = cur_media.take() {
                        if let Some(md5) = &m.md5 {
                            if let Some((sha, bytes)) = sns_cache.get(md5) {
                                staged_blobs
                                    .entry(sha.clone())
                                    .or_insert_with(|| bytes.clone());
                                m.blob_sha256 = Some(sha.clone());
                            }
                        }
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

    let media_json = (!media_list.is_empty())
        .then(|| serde_json::to_string(&media_list).ok())
        .flatten();
    let likes_json = (!likes.is_empty())
        .then(|| serde_json::to_string(&likes).ok())
        .flatten();
    let comments_json = (!comments.is_empty())
        .then(|| serde_json::to_string(&comments).ok())
        .flatten();

    MomentInput {
        tid: tid.to_string(),
        author,
        posted_ts,
        text,
        location,
        link_title,
        link_url,
        media_json,
        likes_json,
        comments_json,
        raw_xml: xml.to_string(),
    }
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
