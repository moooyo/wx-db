//! `Manifest.db` indexing, domain/path resolution, WCDB Zstd dictionary pool, and read-only
//! SQLite snapshot opening for unencrypted iOS Finder backups.

use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File},
    io::Cursor,
    path::{Path, PathBuf},
};

use aes::{
    cipher::{BlockDecryptMut, KeyIvInit},
    Aes256,
};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};

use crate::wechat::normalize::{
    md5_hex, read_bounded, resolve_existing_file_within_root, zstd_decompress_bounded,
    MAX_ZSTD_DICT_DECOMPRESS_BYTES, MAX_ZSTD_MESSAGE_DECOMPRESS_BYTES,
};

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
    pub(super) backup_root: PathBuf,
    pub(super) db: PathBuf,
    pub(super) wal: Option<PathBuf>,
}

pub(super) struct IosBackupIndex {
    pub(super) backup_root: PathBuf,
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
            return zstd_decompress_bounded(blob, MAX_ZSTD_MESSAGE_DECOMPRESS_BYTES);
        }
        let Some(dict) = self.dicts.get(&dict_id) else {
            bail!(
                "missing WCDB Zstd dictionary id={dict_id} (loaded: {:?}); pass --dict-dir",
                self.loaded_ids
            );
        };
        let mut dec = zstd::stream::Decoder::with_prepared_dictionary(Cursor::new(blob), dict)?;
        dec.window_log_max(24)?;
        read_bounded(dec, MAX_ZSTD_MESSAGE_DECOMPRESS_BYTES)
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
    let meta = fs::metadata(path)?;
    ensure!(
        meta.len() <= MAX_ZSTD_DICT_DECOMPRESS_BYTES as u64,
        "Zstd dictionary {} exceeds size limit of {} bytes",
        path.display(),
        MAX_ZSTD_DICT_DECOMPRESS_BYTES
    );
    let raw = fs::read(path)?;
    if raw.len() >= 8 && raw[..4] == ZSTD_DICT_MAGIC {
        return Ok(raw);
    }
    if raw.len() >= 4 && raw[..4] == ZSTD_FRAME_MAGIC {
        return zstd_decompress_bounded(&raw, MAX_ZSTD_DICT_DECOMPRESS_BYTES);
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
    let out = zstd_decompress_bounded(slice, MAX_ZSTD_DICT_DECOMPRESS_BYTES)?;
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

/// Validate an iOS `Manifest.db` `fileID` as a strict 40-character ASCII hex SHA-1 digest.
pub(super) fn is_valid_ios_file_id(file_id: &str) -> bool {
    file_id.len() == 40 && file_id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Resolve `<backup_root>/<fileID[0..2]>/<fileID>`, rejecting malformed IDs, symlinks, and any
/// target escaping `canonical_backup_dir`.
pub(super) fn resolve_ios_backup_file(
    canonical_backup_dir: &Path,
    file_id: &str,
) -> Option<PathBuf> {
    if !is_valid_ios_file_id(file_id) {
        return None;
    }
    let phys = canonical_backup_dir.join(&file_id[..2]).join(file_id);
    resolve_existing_file_within_root(canonical_backup_dir, &phys)
}

pub(super) fn index_ios_backup(backup_dir: &Path, wxid: &str) -> Result<IosBackupIndex> {
    let canonical_backup_dir = fs::canonicalize(backup_dir).with_context(|| {
        format!(
            "Manifest.db not found in {} (pass the UDID backup folder after Finder backup completes)",
            backup_dir.display()
        )
    })?;
    let manifest_raw = canonical_backup_dir.join("Manifest.db");
    let Some(manifest_path) =
        resolve_existing_file_within_root(&canonical_backup_dir, &manifest_raw)
    else {
        bail!(
            "Manifest.db not found or is an invalid symlink in {} (pass the UDID backup folder after Finder backup completes)",
            backup_dir.display()
        );
    };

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
        if !is_valid_ios_file_id(&file_id) {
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
        let Some(phys) = resolve_ios_backup_file(&canonical_backup_dir, &file_id) else {
            continue;
        };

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
            backup_root: canonical_backup_dir.clone(),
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
        backup_root: canonical_backup_dir,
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
    let safe_db = resolve_existing_file_within_root(&files.backup_root, &files.db)
        .with_context(|| {
            format!(
                "refusing to open {} outside iOS backup root or via symlink",
                files.name
            )
        })?;
    let db = File::open(&safe_db).with_context(|| format!("failed to open {}", files.name))?;
    let wal = match files.wal.as_ref() {
        Some(wal_path) => {
            let safe_wal = resolve_existing_file_within_root(&files.backup_root, wal_path)
                .with_context(|| {
                    format!(
                        "refusing to open WAL for {} outside iOS backup root or via symlink",
                        files.name
                    )
                })?;
            Some(
                File::open(&safe_wal)
                    .with_context(|| format!("failed to open WAL for {}", files.name))?,
            )
        }
        None => None,
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ios_file_id_strictly() {
        assert!(is_valid_ios_file_id(
            "0123456789abcdef0123456789abcdef01234567"
        ));
        assert!(is_valid_ios_file_id(
            "0123456789ABCDEF0123456789ABCDEF01234567"
        ));
        assert!(!is_valid_ios_file_id(""));
        assert!(!is_valid_ios_file_id("short"));
        assert!(!is_valid_ios_file_id("/Users/victim/.ssh/id_rsa"));
        assert!(!is_valid_ios_file_id(
            "../../../../Users/victim/.ssh/id_rsa0000"
        ));
        // Non-ASCII multi-byte UTF-8 must be rejected cleanly without panicking on slicing.
        assert!(!is_valid_ios_file_id("\u{4e2d}\u{6587}\u{4e2d}\u{6587}"));
        assert!(!is_valid_ios_file_id(
            "0123456789abcdef0123456789abcdef0123456g"
        ));
    }

    #[test]
    fn index_ios_backup_rejects_traversal_non_ascii_and_symlink_file_ids() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let backup_dir = tmp.path().join("backup");
        fs::create_dir_all(&backup_dir)?;
        let secret = tmp.path().join("secret.txt");
        fs::write(&secret, b"private-ssh-key")?;

        let wxid = "wxid_owner";
        let acct_md5 = md5_hex(wxid);
        let peer_md5 = md5_hex("wxid_peer");

        let manifest = Connection::open(backup_dir.join("Manifest.db"))?;
        manifest.execute(
            "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, flags INTEGER)",
            [],
        )?;

        // 1. Absolute path fileID
        manifest.execute(
            "INSERT INTO Files VALUES (?1, ?2, ?3, 1)",
            rusqlite::params![
                secret.to_string_lossy().to_string(),
                WECHAT_IOS_DOMAIN,
                format!("Documents/{acct_md5}/Audio/{peer_md5}/1.aud")
            ],
        )?;
        // 2. Relative traversal fileID
        manifest.execute(
            "INSERT INTO Files VALUES (?1, ?2, ?3, 1)",
            rusqlite::params![
                "../../secret.txt",
                WECHAT_IOS_DOMAIN,
                format!("Documents/{acct_md5}/Audio/{peer_md5}/2.aud")
            ],
        )?;
        // 3. Multi-byte UTF-8 fileID (previously panicked on `&file_id[..2]`)
        manifest.execute(
            "INSERT INTO Files VALUES (?1, ?2, ?3, 1)",
            rusqlite::params![
                "\u{4e2d}\u{6587}\u{8def}\u{5f84}",
                WECHAT_IOS_DOMAIN,
                format!("Documents/{acct_md5}/Audio/{peer_md5}/3.aud")
            ],
        )?;

        // 4. Symlinked valid 40-hex fileID escaping backup_dir (Unix)
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_fid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let shard = backup_dir.join("aa");
            fs::create_dir_all(&shard)?;
            symlink(&secret, shard.join(sym_fid))?;
            manifest.execute(
                "INSERT INTO Files VALUES (?1, ?2, ?3, 1)",
                rusqlite::params![
                    sym_fid,
                    WECHAT_IOS_DOMAIN,
                    format!("Documents/{acct_md5}/Audio/{peer_md5}/4.aud")
                ],
            )?;
        }

        // 5. Valid in-root 40-hex fileID
        let ok_fid = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let ok_shard = backup_dir.join("bb");
        fs::create_dir_all(&ok_shard)?;
        fs::write(ok_shard.join(ok_fid), b"#!SILK_V3ok")?;
        manifest.execute(
            "INSERT INTO Files VALUES (?1, ?2, ?3, 1)",
            rusqlite::params![
                ok_fid,
                WECHAT_IOS_DOMAIN,
                format!("Documents/{acct_md5}/Audio/{peer_md5}/5.aud")
            ],
        )?;

        let idx = index_ios_backup(&backup_dir, wxid)?;
        assert_eq!(idx.voices.len(), 1);
        assert!(idx.voices.contains_key(&(peer_md5, 5)));
        Ok(())
    }

    #[test]
    fn zstd_dict_pool_rejects_decompression_bomb() -> Result<()> {
        let pool = ZstdDictPool {
            dicts: HashMap::new(),
            loaded_ids: Vec::new(),
        };
        let bomb_plain = vec![0u8; MAX_ZSTD_MESSAGE_DECOMPRESS_BYTES + 4096];
        let bomb = zstd::stream::encode_all(Cursor::new(&bomb_plain), 1)?;
        assert!(pool.decompress(&bomb).is_err());

        let ok = zstd::stream::encode_all(Cursor::new(b"safe ios msg"), 1)?;
        assert_eq!(pool.decompress(&ok)?, b"safe ios msg");
        Ok(())
    }
}
