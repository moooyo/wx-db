//! `Manifest.db` indexing, domain/path resolution, WCDB Zstd dictionary pool, and read-only
//! SQLite snapshot opening for unencrypted iOS Finder backups.

use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File},
    io::{Cursor, Read},
    path::{Path, PathBuf},
};

use aes::{
    cipher::{BlockDecryptMut, KeyIvInit},
    Aes256,
};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};

use crate::wechat::normalize::md5_hex;

type Aes256CbcDec = cbc::Decryptor<Aes256>;

pub(super) const WECHAT_IOS_DOMAIN: &str = "AppDomain-com.tencent.xin";
pub(super) const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const ZSTD_DICT_MAGIC: [u8; 4] = [0x37, 0xA4, 0x30, 0xEC];

#[derive(Debug, Clone, Default)]
pub(super) struct IosImagePaths {
    pub(super) hd: Option<PathBuf>,
    pub(super) regular: Option<PathBuf>,
    pub(super) mid: Option<PathBuf>,
    pub(super) thumb: Option<PathBuf>,
    pub(super) live_video: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct IosVideoPaths {
    pub(super) mp4: Option<PathBuf>,
    pub(super) thumb: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub(super) struct IosRecordMedia {
    pub(super) stem: String,
    pub(super) is_thumb: bool,
    pub(super) path: PathBuf,
}

#[derive(Debug, Clone)]
pub(super) struct IosDbFiles {
    pub(super) name: String,
    pub(super) is_biz: bool,
    pub(super) db: PathBuf,
    pub(super) wal: Option<PathBuf>,
}

pub(super) struct IosBackupIndex {
    pub(super) account_md5: String,
    pub(super) discovered_accounts: Vec<String>,
    pub(super) contact_db: Option<IosDbFiles>,
    pub(super) mm_db: Option<IosDbFiles>,
    pub(super) brand_timeline_db: Option<IosDbFiles>,
    pub(super) message_dbs: Vec<IosDbFiles>,
    pub(super) moments_db: Option<IosDbFiles>,
    pub(super) emoticon_db: Option<IosDbFiles>,
    pub(super) session_db: Option<IosDbFiles>,
    pub(super) images: HashMap<(String, i64), IosImagePaths>,
    pub(super) voices: HashMap<(String, i64), PathBuf>,
    pub(super) videos: HashMap<(String, i64), IosVideoPaths>,
    pub(super) files: HashMap<(String, i64), Vec<(String, PathBuf)>>,
    pub(super) record_media: HashMap<(String, i64), Vec<IosRecordMedia>>,
}

/// Prepared WCDB Zstd dictionaries indexed by 32-bit Zstd dictionary ID.
pub(super) struct ZstdDictPool {
    dicts: HashMap<u32, zstd::dict::DecoderDictionary<'static>>,
    pub(super) loaded_ids: Vec<u32>,
}

impl ZstdDictPool {
    pub(super) fn load(dict_dir: Option<&Path>) -> Result<Self> {
        let dir = match dict_dir {
            Some(p) => Some(p.to_path_buf()),
            None => default_dict_dir().filter(|p| p.is_dir()),
        };
        let mut dicts = HashMap::new();
        if let Some(d) = dir {
            if d.is_dir() {
                for entry in fs::read_dir(&d)?.flatten() {
                    let p = entry.path();
                    if !p.is_file() {
                        continue;
                    }
                    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
                    if !matches!(ext, "bin" | "dict" | "zstd") {
                        continue;
                    }
                    if let Ok(raw) = load_or_decrypt_zstd_dict(&p) {
                        if raw.len() >= 8 && raw[..4] == ZSTD_DICT_MAGIC {
                            let id = u32::from_le_bytes(raw[4..8].try_into().unwrap());
                            dicts
                                .entry(id)
                                .or_insert_with(|| zstd::dict::DecoderDictionary::copy(&raw));
                        }
                    }
                }
            }
        }
        let mut loaded_ids: Vec<u32> = dicts.keys().copied().collect();
        loaded_ids.sort_unstable();
        Ok(Self { dicts, loaded_ids })
    }

    pub(super) fn decompress(&self, blob: &[u8]) -> Result<Vec<u8>> {
        if blob.len() < 5 || blob[..4] != ZSTD_FRAME_MAGIC {
            return Ok(blob.to_vec());
        }
        let dict_id = parse_zstd_frame_dict_id(blob)?;
        if dict_id == 0 {
            let mut dec = zstd::stream::Decoder::new(Cursor::new(blob))?;
            let mut out = Vec::new();
            dec.read_to_end(&mut out)?;
            return Ok(out);
        }
        let Some(dict) = self.dicts.get(&dict_id) else {
            bail!(
                "missing WCDB Zstd dictionary id={dict_id} (loaded: {:?}); pass --dict-dir",
                self.loaded_ids
            );
        };
        let mut dec = zstd::stream::Decoder::with_prepared_dictionary(Cursor::new(blob), dict)?;
        let mut out = Vec::new();
        dec.read_to_end(&mut out)?;
        Ok(out)
    }
}

fn default_dict_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join("Library/Application Support/wx-db/ios-dicts"))
}

/// Load a plaintext Zstd dictionary (`37 a4 30 ec`) or decrypt a WeChat IPA `*.zstd`
/// dictionary (AES-256-CBC with key = ASCII hex of `md5("WCKey")`, zero IV, then Zstd frame).
fn load_or_decrypt_zstd_dict(path: &Path) -> Result<Vec<u8>> {
    let raw = fs::read(path)?;
    if raw.len() >= 8 && raw[..4] == ZSTD_DICT_MAGIC {
        return Ok(raw);
    }
    if raw.len() >= 4 && raw[..4] == ZSTD_FRAME_MAGIC {
        let mut dec = zstd::stream::Decoder::new(Cursor::new(&raw))?;
        let mut out = Vec::new();
        dec.read_to_end(&mut out)?;
        return Ok(out);
    }
    ensure!(
        raw.len() >= 16 && raw.len() % 16 == 0,
        "unexpected dictionary length for {}",
        path.display()
    );
    let key_ascii = md5_hex("WCKey");
    let key: [u8; 32] = key_ascii.as_bytes().try_into().unwrap();
    let iv = [0u8; 16];
    let mut buf = raw;
    let mut dec = Aes256CbcDec::new(&key.into(), &iv.into());
    for blk in buf.as_chunks_mut::<16>().0 {
        dec.decrypt_block_mut(aes::cipher::generic_array::GenericArray::from_mut_slice(
            blk,
        ));
    }
    // Strip PKCS7 padding if valid before decompressing Zstd frame.
    let mut slice = buf.as_slice();
    if let Some(&pad) = slice.last() {
        let p = pad as usize;
        if (1..=16).contains(&p)
            && slice.len() >= p
            && slice[slice.len() - p..].iter().all(|&b| b == pad)
        {
            slice = &slice[..slice.len() - p];
        }
    }
    let mut zdec = zstd::stream::Decoder::new(Cursor::new(slice))?;
    let mut out = Vec::new();
    zdec.read_to_end(&mut out)?;
    ensure!(
        out.len() >= 8 && out[..4] == ZSTD_DICT_MAGIC,
        "decrypted {} is not a valid Zstd dictionary",
        path.display()
    );
    Ok(out)
}

fn parse_zstd_frame_dict_id(blob: &[u8]) -> Result<u32> {
    ensure!(blob.len() >= 5 && blob[..4] == ZSTD_FRAME_MAGIC);
    let fhd = blob[4];
    let single_seg = (fhd & 0x20) != 0;
    let did_flag = fhd & 0x03;
    let mut pos = 5usize;
    if !single_seg {
        pos += 1; // Window_Descriptor byte
    }
    let id = match did_flag {
        0 => 0,
        1 => {
            ensure!(blob.len() > pos, "truncated zstd 1B dict id");
            blob[pos] as u32
        }
        2 => {
            ensure!(blob.len() >= pos + 2, "truncated zstd 2B dict id");
            u16::from_le_bytes([blob[pos], blob[pos + 1]]) as u32
        }
        3 => {
            ensure!(blob.len() >= pos + 4, "truncated zstd 4B dict id");
            u32::from_le_bytes([blob[pos], blob[pos + 1], blob[pos + 2], blob[pos + 3]])
        }
        _ => unreachable!(),
    };
    Ok(id)
}

// ---------------------------------------------------------------------------
// Manifest.db indexing & WAL-safe SQLite opening
// ---------------------------------------------------------------------------

pub(super) fn index_ios_backup(backup_dir: &Path, wxid: &str) -> Result<IosBackupIndex> {
    let manifest_path = backup_dir.join("Manifest.db");
    ensure!(
        manifest_path.is_file(),
        "Manifest.db not found in {} (pass the UDID backup folder after Finder backup completes)",
        backup_dir.display()
    );

    let conn = Connection::open_with_flags(&manifest_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| {
            format!(
                "failed to open {} — if the iOS backup is encrypted, please create an unencrypted Finder backup",
                manifest_path.display()
            )
        })?;
    conn.query_row("SELECT 1 FROM Files LIMIT 1", [], |r| r.get::<_, i64>(0))
        .context(
            "Manifest.db is unreadable or encrypted; uncheck 'Encrypt local backup' in Finder",
        )?;

    let account_md5 = md5_hex(wxid);
    let prefix = format!("Documents/{account_md5}/");

    let mut stmt =
        conn.prepare("SELECT fileID, relativePath FROM Files WHERE domain = ?1 AND flags = 1")?;
    let mut rows = stmt.query([WECHAT_IOS_DOMAIN])?;

    type DbPathPair = (Option<PathBuf>, Option<PathBuf>);
    let mut discovered_set: BTreeSet<String> = BTreeSet::new();
    let mut db_map: HashMap<String, DbPathPair> = HashMap::new();
    let mut images: HashMap<(String, i64), IosImagePaths> = HashMap::new();
    let mut voices: HashMap<(String, i64), PathBuf> = HashMap::new();
    let mut videos: HashMap<(String, i64), IosVideoPaths> = HashMap::new();
    let mut files: HashMap<(String, i64), Vec<(String, PathBuf)>> = HashMap::new();
    let mut record_media: HashMap<(String, i64), Vec<IosRecordMedia>> = HashMap::new();

    while let Some(r) = rows.next()? {
        let file_id: String = r.get(0)?;
        let rel: String = r.get(1)?;
        if file_id.len() < 2 {
            continue;
        }
        if let Some(after_docs) = rel.strip_prefix("Documents/") {
            if let Some((seg, _)) = after_docs.split_once('/') {
                if seg.len() == 32 && seg.bytes().all(|b| b.is_ascii_hexdigit()) {
                    discovered_set.insert(seg.to_ascii_lowercase());
                }
            }
        }
        let Some(sub) = rel.strip_prefix(&prefix) else {
            continue;
        };
        let phys = backup_dir.join(&file_id[..2]).join(&file_id);
        if !phys.is_file() {
            continue;
        }

        // Track SQLite DBs (and companion -wal) under DB/, Brand/, wc/, Emoticon/DB/, session/.
        if matches_tracked_db_rel(sub) {
            if let Some(base) = sub.strip_suffix("-wal") {
                db_map.entry(base.to_string()).or_default().1 = Some(phys);
            } else if sub.ends_with("-shm") {
                // Ignored: read-only VFS overlays committed WAL frames directly without -shm.
            } else {
                db_map.entry(sub.to_string()).or_default().0 = Some(phys);
            }
            continue;
        }

        // Images and Live Photo companion videos under Img/ and ImgV2/.
        if let Some(rest) = sub
            .strip_prefix("Img/")
            .or_else(|| sub.strip_prefix("ImgV2/"))
        {
            let is_v2 = sub.starts_with("ImgV2/");
            if let Some((room_md5, fname)) = rest.split_once('/') {
                if !fname.contains('/') {
                    let room_md5 = room_md5.to_ascii_lowercase();
                    if let Some(id) = fname
                        .strip_suffix(".pic_hd.mp4")
                        .and_then(|s| s.parse().ok())
                    {
                        let e = images.entry((room_md5, id)).or_default();
                        if is_v2 || e.live_video.is_none() {
                            e.live_video = Some(phys);
                        }
                    } else if let Some(id) =
                        fname.strip_suffix(".pic.mp4").and_then(|s| s.parse().ok())
                    {
                        let e = images.entry((room_md5, id)).or_default();
                        if e.live_video.is_none() {
                            e.live_video = Some(phys);
                        }
                    } else if let Some(id) =
                        fname.strip_suffix(".pic_hd").and_then(|s| s.parse().ok())
                    {
                        let e = images.entry((room_md5, id)).or_default();
                        if is_v2 || e.hd.is_none() {
                            e.hd = Some(phys);
                        }
                    } else if let Some(id) = fname.strip_suffix(".pic").and_then(|s| s.parse().ok())
                    {
                        images.entry((room_md5, id)).or_default().regular = Some(phys);
                    } else if let Some(id) =
                        fname.strip_suffix(".pic_mid").and_then(|s| s.parse().ok())
                    {
                        images.entry((room_md5, id)).or_default().mid = Some(phys);
                    } else if let Some(id) =
                        fname.strip_suffix(".pic_thum").and_then(|s| s.parse().ok())
                    {
                        images.entry((room_md5, id)).or_default().thumb = Some(phys);
                    }
                }
            }
            continue;
        }

        if let Some(rest) = sub.strip_prefix("Audio/") {
            if let Some((room_md5, fname)) = rest.split_once('/') {
                if !fname.contains('/') {
                    if let Some(id) = fname.strip_suffix(".aud").and_then(|s| s.parse().ok()) {
                        voices.insert((room_md5.to_ascii_lowercase(), id), phys);
                    }
                }
            }
            continue;
        }

        if let Some(rest) = sub.strip_prefix("Video/") {
            if let Some((room_md5, fname)) = rest.split_once('/') {
                if !fname.contains('/') {
                    let room_md5 = room_md5.to_ascii_lowercase();
                    if let Some(id) = fname.strip_suffix(".mp4").and_then(|s| s.parse().ok()) {
                        videos.entry((room_md5, id)).or_default().mp4 = Some(phys);
                    } else if let Some(id) = fname
                        .strip_suffix(".video_thum")
                        .and_then(|s| s.parse().ok())
                    {
                        videos.entry((room_md5, id)).or_default().thumb = Some(phys);
                    }
                }
            }
            continue;
        }

        // OpenData/: strictly separate appmsg `.pic_thum` card thumbnails, merged-forward
        // `.record_thumb`/`.record_dat` nested media, and real chat files (`sub_type=6`).
        if let Some(rest) = sub.strip_prefix("OpenData/") {
            if let Some((room_md5, after_room)) = rest.split_once('/') {
                let room_md5 = room_md5.to_ascii_lowercase();
                if let Some((id_str, fname)) = after_room.split_once('/') {
                    if let Ok(id) = id_str.parse::<i64>() {
                        if let Some(stem) = fname
                            .strip_suffix(".record_thumb")
                            .or_else(|| fname.strip_suffix(".record_thumb_cmid"))
                        {
                            record_media
                                .entry((room_md5, id))
                                .or_default()
                                .push(IosRecordMedia {
                                    stem: stem.to_string(),
                                    is_thumb: true,
                                    path: phys,
                                });
                        } else if let Some(stem) = fname.strip_suffix(".record_dat") {
                            record_media
                                .entry((room_md5, id))
                                .or_default()
                                .push(IosRecordMedia {
                                    stem: stem.to_string(),
                                    is_thumb: false,
                                    path: phys,
                                });
                        } else if !fname.ends_with(".pic_thum") && !fname.ends_with(".tmp") {
                            files
                                .entry((room_md5, id))
                                .or_default()
                                .push((fname.to_string(), phys));
                        }
                    }
                } else if !after_room.ends_with(".pic_thum") && !after_room.ends_with(".tmp") {
                    if let Some((id_str, _ext)) = after_room.split_once('.') {
                        if let Ok(id) = id_str.parse::<i64>() {
                            files
                                .entry((room_md5, id))
                                .or_default()
                                .push((after_room.to_string(), phys));
                        }
                    }
                }
            }
        }
    }

    let mut contact_db = None;
    let mut mm_db = None;
    let mut brand_timeline_db = None;
    let mut moments_db = None;
    let mut emoticon_db = None;
    let mut session_db = None;
    let mut message_dbs = Vec::new();

    for (rel_key, (db, wal)) in db_map {
        let Some(db_path) = db else {
            continue;
        };
        let is_biz = rel_key == "Brand/BrandMsg.db";
        let entry = IosDbFiles {
            name: rel_key.clone(),
            is_biz,
            db: db_path,
            wal,
        };
        match rel_key.as_str() {
            "DB/WCDB_Contact.sqlite" => contact_db = Some(entry),
            "brandTimelineMsg/message.db" => brand_timeline_db = Some(entry),
            "wc/wc005_008.db" => moments_db = Some(entry),
            "Emoticon/DB/Emoticon.sqlite" => emoticon_db = Some(entry),
            "session/session.db" => session_db = Some(entry),
            "DB/MM.sqlite" => {
                mm_db = Some(entry.clone());
                message_dbs.push(entry);
            }
            "Brand/BrandMsg.db" => message_dbs.push(entry),
            k if k.starts_with("DB/message_") && k.ends_with(".sqlite") => message_dbs.push(entry),
            _ => {}
        }
    }

    message_dbs.sort_by(|a, b| message_db_sort_key(&a.name).cmp(&message_db_sort_key(&b.name)));

    Ok(IosBackupIndex {
        account_md5,
        discovered_accounts: discovered_set.into_iter().collect(),
        contact_db,
        mm_db,
        brand_timeline_db,
        message_dbs,
        moments_db,
        emoticon_db,
        session_db,
        images,
        voices,
        videos,
        files,
        record_media,
    })
}

fn matches_tracked_db_rel(sub: &str) -> bool {
    let base = sub
        .strip_suffix("-wal")
        .or_else(|| sub.strip_suffix("-shm"))
        .unwrap_or(sub);
    matches!(
        base,
        "DB/WCDB_Contact.sqlite"
            | "DB/MM.sqlite"
            | "Brand/BrandMsg.db"
            | "brandTimelineMsg/message.db"
            | "wc/wc005_008.db"
            | "Emoticon/DB/Emoticon.sqlite"
            | "session/session.db"
    ) || (base.starts_with("DB/message_") && base.ends_with(".sqlite"))
}

fn message_db_sort_key(name: &str) -> (u8, u64, &str) {
    if name == "DB/MM.sqlite" {
        return (0, 0, name);
    }
    if let Some(num) = name
        .strip_prefix("DB/message_")
        .and_then(|s| s.strip_suffix(".sqlite"))
        .and_then(|s| s.parse::<u64>().ok())
    {
        return (1, num, name);
    }
    if name == "Brand/BrandMsg.db" {
        return (2, 0, name);
    }
    (3, 0, name)
}

pub(super) fn open_ios_sqlite(files: &IosDbFiles) -> Result<Connection> {
    let db = File::open(&files.db).with_context(|| format!("failed to open {}", files.name))?;
    let wal = files.wal.as_ref().map(File::open).transpose()
        .with_context(|| format!("failed to open WAL for {}", files.name))?;
    wx_sqlcipher_vfs::open_readonly_snapshot(db, wal, None)
        .with_context(|| format!("failed to open {} via read-only VFS", files.name))
}

pub(super) fn list_ios_chat_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Chat_%' AND name NOT LIKE 'ChatExt%' ORDER BY name",
    )?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}
