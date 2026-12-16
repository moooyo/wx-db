//! Read-only unencrypted iOS Finder backup WeChat importer.
//!
//! Reads `Manifest.db` under an unencrypted macOS Finder / iTunes backup directory
//! (`~/Library/Application Support/MobileSync/Backup/<UDID>/`), locates the plaintext
//! WeChat container (`AppDomain-com.tencent.xin` -> `Documents/<md5(wxid)>/`), and
//! extracts contacts (Friend + OpenIMContact + labels + group notices), official-account
//! pushes (`Brand/BrandMsg.db` & `brandTimelineMsg/message.db`), chat messages
//! (`message_*.sqlite` with WCDB Zstd dictionary decompression), media (`Img/`, `ImgV2/`
//! including Live Photo companion `.mp4`, `Audio/`, `Video/`, `OpenData/` including
//! forwarded `.record_*` nested media), Moments (`wc/wc005_008.db`), emoticon packs/items
//! (`Emoticon.sqlite`), pinned sessions (`session.db`), transfer/red-envelope status rows
//! (`MM.sqlite` `Message*BizExtTable*`), and friend requests (`Hello_*`).
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::{self, BufReader, BufWriter, Cursor, Read, Write},
    path::{Path, PathBuf},
    process::Command,
};

use aes::{
    cipher::{BlockDecryptMut, KeyIvInit},
    Aes256,
};
use anyhow::{bail, ensure, Context, Result};
use quick_xml::{events::Event, Reader};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    articles::push::{extract_push_articles, normalize_article_url},
    db::{
        now_ms, ArchiveDb, ArticleInput, AttachmentInput, ContactInput, EmoticonInput,
        EmoticonPackageInput, FriendRequestInput, IngestRecord, MessageInput, MomentInput,
        RoomMembersInput, SessionMetaInput, TransferInput,
    },
    objects, search,
    wechat::{
        dir_has_files,
        extract::md5_hex,
        lock_spool,
        media::decode_dat,
        rich, shell_single_quote,
        sns::{MomentComment, MomentLike, MomentMedia},
        validate_remote_path, validate_ssh_host,
    },
};

type Aes256CbcDec = cbc::Decryptor<Aes256>;

const WECHAT_IOS_DOMAIN: &str = "AppDomain-com.tencent.xin";
const DEFAULT_MAX_RECORDS_PER_BATCH: usize = 20_000;
const STREAM_BUF_LEN: usize = 64 * 1024;
const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const ZSTD_DICT_MAGIC: [u8; 4] = [0x37, 0xA4, 0x30, 0xEC];

#[derive(Debug, Clone, Default)]
struct IosImagePaths {
    hd: Option<PathBuf>,
    regular: Option<PathBuf>,
    mid: Option<PathBuf>,
    thumb: Option<PathBuf>,
    live_video: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
struct IosVideoPaths {
    mp4: Option<PathBuf>,
    thumb: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct IosRecordMedia {
    stem: String,
    is_thumb: bool,
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct IosDbFiles {
    name: String,
    is_biz: bool,
    db: PathBuf,
    wal: Option<PathBuf>,
    shm: Option<PathBuf>,
}

struct IosBackupIndex {
    account_md5: String,
    discovered_accounts: Vec<String>,
    contact_db: Option<IosDbFiles>,
    mm_db: Option<IosDbFiles>,
    brand_timeline_db: Option<IosDbFiles>,
    message_dbs: Vec<IosDbFiles>,
    moments_db: Option<IosDbFiles>,
    emoticon_db: Option<IosDbFiles>,
    session_db: Option<IosDbFiles>,
    images: HashMap<(String, i64), IosImagePaths>,
    voices: HashMap<(String, i64), PathBuf>,
    videos: HashMap<(String, i64), IosVideoPaths>,
    files: HashMap<(String, i64), Vec<(String, PathBuf)>>,
    record_media: HashMap<(String, i64), Vec<IosRecordMedia>>,
}

/// Prepared WCDB Zstd dictionaries indexed by 32-bit Zstd dictionary ID.
struct ZstdDictPool {
    dicts: HashMap<u32, zstd::dict::DecoderDictionary<'static>>,
    loaded_ids: Vec<u32>,
}

impl ZstdDictPool {
    fn load(dict_dir: Option<&Path>) -> Result<Self> {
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

    fn decompress(&self, blob: &[u8]) -> Result<Vec<u8>> {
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

#[derive(Debug, Clone, Serialize)]
pub struct IosDoctorReport {
    pub backup_dir: String,
    pub wxid: String,
    pub account_md5: String,
    pub discovered_accounts: Vec<String>,
    pub loaded_zstd_dicts: Vec<u32>,
    pub contact_db_found: bool,
    pub brand_timeline_db_found: bool,
    pub moments_db_found: bool,
    pub emoticon_db_found: bool,
    pub session_db_found: bool,
    pub message_dbs: Vec<String>,
    pub chat_tables_found: usize,
    pub image_entries: usize,
    pub live_video_entries: usize,
    pub voice_entries: usize,
    pub video_entries: usize,
    pub file_entries: usize,
    pub record_media_entries: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IosImportState {
    pub source_batch: String,
    #[serde(default)]
    pub contacts_done: bool,
    #[serde(default)]
    pub extras_done: bool,
    #[serde(default)]
    pub supplemental_done: bool,
    #[serde(default)]
    pub completed_tables: BTreeSet<String>,
}

impl Default for IosImportState {
    fn default() -> Self {
        Self {
            source_batch: format!("ios-{}", &Uuid::new_v4().to_string()[..8]),
            contacts_done: false,
            extras_done: false,
            supplemental_done: false,
            completed_tables: BTreeSet::new(),
        }
    }
}

impl IosImportState {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
        tmp.write_all(&serde_json::to_vec_pretty(self)?)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct IosImportReport {
    pub backup_dir: String,
    pub account_md5: String,
    pub loaded_zstd_dicts: Vec<u32>,
    pub contacts_extracted: usize,
    pub moments_extracted: usize,
    pub emoticons_extracted: usize,
    pub sessions_extracted: usize,
    pub brand_timeline_extracted: usize,
    pub transfers_extracted: usize,
    pub friend_requests_extracted: usize,
    pub live_videos_extracted: usize,
    pub tables_scanned: usize,
    pub tables_skipped: usize,
    pub messages_extracted: usize,
    pub zstd_decompressed: usize,
    pub zstd_failed: usize,
    pub blobs_staged: usize,
    pub blob_bytes_staged: u64,
    pub batches_delivered: usize,
}

/// Read-only diagnostic inspecting an unencrypted iOS Finder backup for WeChat data.
pub fn ios_doctor(
    backup_dir: &Path,
    wxid: &str,
    dict_dir: Option<&Path>,
) -> Result<IosDoctorReport> {
    let idx = index_ios_backup(backup_dir, wxid)?;
    let dict_pool = ZstdDictPool::load(dict_dir)?;
    let tmp = tempfile::tempdir()?;
    let mut errors = Vec::new();
    let mut chat_tables_found = 0usize;

    if let Some(cdb) = &idx.contact_db {
        if let Err(e) = open_ios_sqlite(cdb, tmp.path()) {
            errors.push(format!("{}: {e}", cdb.name));
        }
    } else {
        errors.push(format!(
            "contact DB (WCDB_Contact.sqlite) not found under Documents/{}/DB/",
            idx.account_md5
        ));
    }

    for mdb in &idx.message_dbs {
        match open_ios_sqlite(mdb, tmp.path()).and_then(|c| list_ios_chat_tables(&c)) {
            Ok(tables) => chat_tables_found += tables.len(),
            Err(e) => errors.push(format!("{}: {e}", mdb.name)),
        }
    }

    let live_video_entries = idx
        .images
        .values()
        .filter(|img| img.live_video.is_some())
        .count();

    Ok(IosDoctorReport {
        backup_dir: backup_dir.display().to_string(),
        wxid: wxid.to_string(),
        account_md5: idx.account_md5,
        discovered_accounts: idx.discovered_accounts,
        loaded_zstd_dicts: dict_pool.loaded_ids,
        contact_db_found: idx.contact_db.is_some(),
        brand_timeline_db_found: idx.brand_timeline_db.is_some(),
        moments_db_found: idx.moments_db.is_some(),
        emoticon_db_found: idx.emoticon_db.is_some(),
        session_db_found: idx.session_db.is_some(),
        message_dbs: idx.message_dbs.iter().map(|d| d.name.clone()).collect(),
        chat_tables_found,
        image_entries: idx.images.len(),
        live_video_entries,
        voice_entries: idx.voices.len(),
        video_entries: idx.videos.len(),
        file_entries: idx.files.len(),
        record_media_entries: idx.record_media.len(),
        errors,
    })
}

/// Standalone local import from an unencrypted iOS Finder backup directly into `archive.db` + `objects/`.
#[allow(clippy::too_many_arguments)]
pub fn ios_collect_standalone(
    backup_dir: &Path,
    wxid: &str,
    state_path: &Path,
    db: &mut ArchiveDb,
    dict_dir: Option<&Path>,
    since_ts: Option<i64>,
    limit_tables: Option<usize>,
    force: bool,
) -> Result<IosImportReport> {
    let idx = index_ios_backup(backup_dir, wxid)?;
    let dict_pool = ZstdDictPool::load(dict_dir)?;
    let mut state = if force {
        IosImportState::default()
    } else {
        IosImportState::load(state_path)?
    };
    let tmp = tempfile::tempdir()?;

    let mut report = IosImportReport {
        backup_dir: backup_dir.display().to_string(),
        account_md5: idx.account_md5.clone(),
        loaded_zstd_dicts: dict_pool.loaded_ids.clone(),
        contacts_extracted: 0,
        moments_extracted: 0,
        emoticons_extracted: 0,
        sessions_extracted: 0,
        brand_timeline_extracted: 0,
        transfers_extracted: 0,
        friend_requests_extracted: 0,
        live_videos_extracted: 0,
        tables_scanned: 0,
        tables_skipped: 0,
        messages_extracted: 0,
        zstd_decompressed: 0,
        zstd_failed: 0,
        blobs_staged: 0,
        blob_bytes_staged: 0,
        batches_delivered: 0,
    };

    let (contact_records, md5_to_handle) = load_ios_contacts(&idx, tmp.path())?;
    if !state.contacts_done || force {
        if !contact_records.is_empty() {
            report.contacts_extracted = contact_records.len();
            db.ingest_batch(&contact_records)?;
            report.batches_delivered += 1;
        }
        state.contacts_done = true;
        state.save(state_path)?;
    }

    if !state.extras_done || force {
        let (extra_records, moments_cnt, emoticons_cnt, sessions_cnt) =
            load_ios_extras(&idx, tmp.path())?;
        report.moments_extracted = moments_cnt;
        report.emoticons_extracted = emoticons_cnt;
        report.sessions_extracted = sessions_cnt;
        if !extra_records.is_empty() {
            db.ingest_batch(&extra_records)?;
            report.batches_delivered += 1;
        }
        state.extras_done = true;
        state.save(state_path)?;
    }

    let mut sink = StandaloneBlobSink {
        db_paths: db.paths().clone(),
        blobs_staged: 0,
        bytes_staged: 0,
    };

    if !state.supplemental_done || force {
        let sup = load_ios_supplemental(
            &idx,
            tmp.path(),
            wxid,
            &state,
            force,
            &md5_to_handle,
            &dict_pool,
            &mut sink,
        )?;
        report.brand_timeline_extracted = sup.brand_timeline;
        report.transfers_extracted = sup.transfers;
        report.friend_requests_extracted = sup.friend_requests;
        report.live_videos_extracted += sup.live_videos;
        if !sup.records.is_empty() {
            db.ingest_batch(&sup.records)?;
            report.batches_delivered += 1;
        }
        state.supplemental_done = true;
        state.save(state_path)?;
    }

    let mut batch: Vec<IngestRecord> = Vec::new();
    let mut pending_tables: Vec<String> = Vec::new();

    'outer: for mdb in &idx.message_dbs {
        let conn = open_ios_sqlite(mdb, tmp.path())?;
        let tables = list_ios_chat_tables(&conn)?;
        for table in tables {
            if let Some(lim) = limit_tables {
                if report.tables_scanned >= lim {
                    break 'outer;
                }
            }
            let table_key = format!("{}:{table}", mdb.name);
            if !force && since_ts.is_none() && state.completed_tables.contains(&table_key) {
                report.tables_skipped += 1;
                continue;
            }
            let room_md5 = table
                .strip_prefix("Chat_")
                .unwrap_or(&table)
                .to_ascii_lowercase();
            let room_id = md5_to_handle
                .get(&room_md5)
                .cloned()
                .unwrap_or_else(|| format!("unknown:{room_md5}"));

            let tstats = extract_ios_chat_table(
                &conn,
                &table,
                &room_id,
                &room_md5,
                mdb.is_biz,
                wxid,
                &state.source_batch,
                since_ts,
                &idx,
                &dict_pool,
                &mut sink,
                &mut batch,
                DEFAULT_MAX_RECORDS_PER_BATCH,
                u64::MAX,
                &mut |recs, _| {
                    if !recs.is_empty() {
                        db.ingest_batch(recs)?;
                        recs.clear();
                        report.batches_delivered += 1;
                    }
                    Ok(())
                },
            )?;
            report.tables_scanned += 1;
            report.messages_extracted += tstats.messages;
            report.zstd_decompressed += tstats.zstd_ok;
            report.zstd_failed += tstats.zstd_fail;
            report.live_videos_extracted += tstats.live_videos;
            pending_tables.push(table_key);

            if batch.len() >= DEFAULT_MAX_RECORDS_PER_BATCH {
                db.ingest_batch(&batch)?;
                batch.clear();
                for tk in pending_tables.drain(..) {
                    state.completed_tables.insert(tk);
                }
                state.save(state_path)?;
                report.batches_delivered += 1;
            }
        }
    }

    if !batch.is_empty() || !pending_tables.is_empty() {
        if !batch.is_empty() {
            db.ingest_batch(&batch)?;
            report.batches_delivered += 1;
        }
        for tk in pending_tables.drain(..) {
            state.completed_tables.insert(tk);
        }
        state.save(state_path)?;
    }

    if report.batches_delivered > 0 {
        search::sync_dirty(db)?;
    }

    report.blobs_staged = sink.blobs_staged;
    report.blob_bytes_staged = sink.bytes_staged;
    Ok(report)
}

/// Streaming, resumable Mac -> Linux import from an unencrypted iOS Finder backup.
///
/// Stages blobs to `<spool>/staged/` and flushes `rsync` + `ssh wx-db ingest` whenever
/// staged bytes reach `batch_mb` MiB or records reach 20,000, saving `<spool>/ios-state.json`
/// after every committed remote batch.
#[allow(clippy::too_many_arguments)]
pub fn ios_sync_to_remote(
    backup_dir: &Path,
    wxid: &str,
    spool_dir: &Path,
    ssh_host: &str,
    remote_root: &str,
    remote_bin: &str,
    dict_dir: Option<&Path>,
    since_ts: Option<i64>,
    batch_mb: u64,
    batch_records: usize,
    no_index: bool,
    force: bool,
) -> Result<IosImportReport> {
    let ssh_host = validate_ssh_host(ssh_host)?;
    let remote_root = validate_remote_path(remote_root, "remote_root")?;
    let remote_bin = validate_remote_path(remote_bin, "remote_bin")?;
    let batch_byte_limit = batch_mb.max(32) * 1024 * 1024;
    let batch_record_limit = batch_records.max(1_000);
    let dict_pool = ZstdDictPool::load(dict_dir)?;

    fs::create_dir_all(spool_dir)?;
    let _lock = lock_spool(spool_dir)?;
    let outbox_dir = spool_dir.join("outbox");
    let staged_dir = spool_dir.join("staged");
    let staged_slots = [spool_dir.join("staged-0"), spool_dir.join("staged-1")];
    fs::create_dir_all(&outbox_dir)?;
    fs::create_dir_all(&staged_dir)?;
    for s in &staged_slots {
        fs::create_dir_all(s)?;
    }

    let state_path = spool_dir.join("ios-state.json");
    let mut state = if force {
        IosImportState::default()
    } else {
        IosImportState::load(&state_path)?
    };

    let mut report = IosImportReport {
        backup_dir: backup_dir.display().to_string(),
        account_md5: String::new(),
        loaded_zstd_dicts: dict_pool.loaded_ids.clone(),
        contacts_extracted: 0,
        moments_extracted: 0,
        emoticons_extracted: 0,
        sessions_extracted: 0,
        brand_timeline_extracted: 0,
        transfers_extracted: 0,
        friend_requests_extracted: 0,
        live_videos_extracted: 0,
        tables_scanned: 0,
        tables_skipped: 0,
        messages_extracted: 0,
        zstd_decompressed: 0,
        zstd_failed: 0,
        blobs_staged: 0,
        blob_bytes_staged: 0,
        batches_delivered: 0,
    };
    // Deliver any leftover outbox batches + staged blobs from an earlier interrupted run.
    for leftover_stage in [&staged_dir, &staged_slots[0], &staged_slots[1]] {
        if leftover_stage.is_dir() && dir_has_files(leftover_stage) {
            rsync_staged_dir(leftover_stage, ssh_host, remote_root)?;
        }
    }
    report.batches_delivered += deliver_spool_batches(
        &outbox_dir,
        &staged_dir,
        ssh_host,
        remote_root,
        remote_bin,
        no_index,
    )?;
    for s in &staged_slots {
        let _ = fs::remove_dir_all(s);
        let _ = fs::create_dir_all(s);
    }

    let idx = index_ios_backup(backup_dir, wxid)?;
    report.account_md5 = idx.account_md5.clone();
    let tmp = tempfile::tempdir()?;

    let (contact_records, md5_to_handle) = load_ios_contacts(&idx, tmp.path())?;
    if !state.contacts_done || force {
        if !contact_records.is_empty() {
            report.contacts_extracted = contact_records.len();
            write_outbox_batch(&outbox_dir, &contact_records)?;
            report.batches_delivered += deliver_spool_batches(
                &outbox_dir,
                &staged_dir,
                ssh_host,
                remote_root,
                remote_bin,
                no_index,
            )?;
            eprintln!(
                "[ios-sync] synced {} contact/group records",
                contact_records.len()
            );
        }
        state.contacts_done = true;
        state.save(&state_path)?;
    }

    if !state.extras_done || force {
        let (extra_records, moments_cnt, emoticons_cnt, sessions_cnt) =
            load_ios_extras(&idx, tmp.path())?;
        report.moments_extracted = moments_cnt;
        report.emoticons_extracted = emoticons_cnt;
        report.sessions_extracted = sessions_cnt;
        if !extra_records.is_empty() {
            write_outbox_batch(&outbox_dir, &extra_records)?;
            report.batches_delivered += deliver_spool_batches(
                &outbox_dir,
                &staged_dir,
                ssh_host,
                remote_root,
                remote_bin,
                no_index,
            )?;
            eprintln!(
                "[ios-sync] synced extras: {} moments, {} emoticons, {} sessions",
                moments_cnt, emoticons_cnt, sessions_cnt
            );
        }
        state.extras_done = true;
        state.save(&state_path)?;
    }

    let mut sup_blobs = 0usize;
    let mut sup_bytes = 0u64;
    if !state.supplemental_done || force {
        let mut sup_sink = SpoolBlobSink::new(&staged_dir);
        let sup = load_ios_supplemental(
            &idx,
            tmp.path(),
            wxid,
            &state,
            force,
            &md5_to_handle,
            &dict_pool,
            &mut sup_sink,
        )?;
        report.brand_timeline_extracted = sup.brand_timeline;
        report.transfers_extracted = sup.transfers;
        report.friend_requests_extracted = sup.friend_requests;
        report.live_videos_extracted += sup.live_videos;
        sup_blobs = sup_sink.total_blobs;
        sup_bytes = sup_sink.total_bytes;
        if !sup.records.is_empty() {
            write_outbox_batch(&outbox_dir, &sup.records)?;
            report.batches_delivered += deliver_spool_batches(
                &outbox_dir,
                &staged_dir,
                ssh_host,
                remote_root,
                remote_bin,
                no_index,
            )?;
            eprintln!(
                "[ios-sync] synced supplemental: {} brand_timeline, {} transfers, {} friend_requests, {} live_videos ({} blobs, {:.1} MiB)",
                sup.brand_timeline,
                sup.transfers,
                sup.friend_requests,
                sup.live_videos,
                sup_blobs,
                sup_bytes as f64 / (1024.0 * 1024.0),
            );
        }
        state.supplemental_done = true;
        state.save(&state_path)?;
    }

    let mut db_tables: Vec<(usize, String)> = Vec::new();
    for (db_idx, mdb) in idx.message_dbs.iter().enumerate() {
        let conn = open_ios_sqlite(mdb, tmp.path())?;
        for table in list_ios_chat_tables(&conn)? {
            db_tables.push((db_idx, table));
        }
    }
    let total_tables = db_tables.len();

    // Double-buffered Mac -> Linux pipeline:
    // Producer extracts & stages into `staged-<slot>` while the delivery thread concurrently
    // runs `rsync` + `ssh wx-db ingest` on the other slot and updates `ios-state.json` on commit.
    struct DeliveryJob {
        slot: usize,
        batch_path: Option<PathBuf>,
        completed_tables: Vec<String>,
        log_msg: String,
    }

    let (job_tx, job_rx) = std::sync::mpsc::sync_channel::<DeliveryJob>(2);
    let (free_tx, free_rx) = std::sync::mpsc::sync_channel::<usize>(2);
    free_tx.send(0).unwrap();
    free_tx.send(1).unwrap();

    let mut cur_slot = free_rx.recv().unwrap();
    let mut sink = SpoolBlobSink::new(&staged_slots[cur_slot]);
    let mut batch_records: Vec<IngestRecord> = Vec::new();
    let mut pending_tables: Vec<String> = Vec::new();
    let mut opened_db: Option<(usize, Connection)> = None;
    let mut seq_num = 0usize;

    let delivered_in_pipeline: usize = std::thread::scope(|scope| -> Result<usize> {
        let state_path_ref = &state_path;
        let staged_slots_ref = &staged_slots;
        let mut consumer_state = state.clone();

        let consumer = scope.spawn(move || -> Result<usize> {
            let mut delivered = 0usize;
            while let Ok(job) = job_rx.recv() {
                if let Some(batch_path) = job.batch_path {
                    deliver_single_batch(
                        &batch_path,
                        &staged_slots_ref[job.slot],
                        ssh_host,
                        remote_root,
                        remote_bin,
                        no_index,
                    )?;
                    delivered += 1;
                }
                if !job.completed_tables.is_empty() {
                    for tk in job.completed_tables {
                        consumer_state.completed_tables.insert(tk);
                    }
                    consumer_state.save(state_path_ref)?;
                }
                if !job.log_msg.is_empty() {
                    eprintln!("{}", job.log_msg);
                }
                let _ = free_tx.send(job.slot);
            }
            Ok(delivered)
        });

        let producer_res: Result<()> = (|| {
            for (pos, (db_idx, table)) in db_tables.into_iter().enumerate() {
                let mdb = &idx.message_dbs[db_idx];
                let table_key = format!("{}:{table}", mdb.name);
                if !force && since_ts.is_none() && state.completed_tables.contains(&table_key) {
                    report.tables_skipped += 1;
                    continue;
                }

                if opened_db.as_ref().map(|(i, _)| *i) != Some(db_idx) {
                    let conn = open_ios_sqlite(mdb, tmp.path())?;
                    opened_db = Some((db_idx, conn));
                }
                let conn = &opened_db.as_ref().unwrap().1;

                let room_md5 = table
                    .strip_prefix("Chat_")
                    .unwrap_or(&table)
                    .to_ascii_lowercase();
                let room_id = md5_to_handle
                    .get(&room_md5)
                    .cloned()
                    .unwrap_or_else(|| format!("unknown:{room_md5}"));

                let mut mid_flushed_msgs = 0usize;
                let tstats = extract_ios_chat_table(
                    conn,
                    &table,
                    &room_id,
                    &room_md5,
                    mdb.is_biz,
                    wxid,
                    &state.source_batch,
                    since_ts,
                    &idx,
                    &dict_pool,
                    &mut sink,
                    &mut batch_records,
                    batch_record_limit,
                    batch_byte_limit,
                    &mut |recs, s| {
                        if !recs.is_empty() {
                            let n = recs.len();
                            seq_num += 1;
                            let bpath = write_outbox_batch_seq(&outbox_dir, seq_num, recs)?;
                            recs.clear();
                            mid_flushed_msgs += n;
                            let done_tables = std::mem::take(&mut pending_tables);
                            let log_msg = format!(
                                "[ios-sync] mid-table batch {} delivered (table {}/{}, {}): total_msgs_so_far ~{}",
                                seq_num,
                                pos + 1,
                                total_tables,
                                table,
                                report.messages_extracted + mid_flushed_msgs,
                            );
                            job_tx
                                .send(DeliveryJob {
                                    slot: cur_slot,
                                    batch_path: Some(bpath),
                                    completed_tables: done_tables,
                                    log_msg,
                                })
                                .map_err(|_| anyhow::anyhow!("delivery worker exited early"))?;
                            cur_slot = free_rx
                                .recv()
                                .map_err(|_| anyhow::anyhow!("delivery worker exited early"))?;
                            s.switch_staged_dir(&staged_slots[cur_slot]);
                        }
                        Ok(())
                    },
                )?;
                report.tables_scanned += 1;
                report.messages_extracted += tstats.messages;
                report.zstd_decompressed += tstats.zstd_ok;
                report.zstd_failed += tstats.zstd_fail;
                report.live_videos_extracted += tstats.live_videos;
                pending_tables.push(table_key);

                if sink.batch_bytes >= batch_byte_limit || batch_records.len() >= batch_record_limit
                {
                    let bpath = if !batch_records.is_empty() {
                        seq_num += 1;
                        let p = write_outbox_batch_seq(&outbox_dir, seq_num, &batch_records)?;
                        batch_records.clear();
                        Some(p)
                    } else {
                        None
                    };
                    let done_tables = std::mem::take(&mut pending_tables);
                    let log_msg = format!(
                        "[ios-sync] batch {} delivered: tables {}/{} (skipped {}), msgs {}, zstd_ok {}, zstd_fail {}, blobs {} ({:.1} MiB)",
                        seq_num,
                        pos + 1,
                        total_tables,
                        report.tables_skipped,
                        report.messages_extracted,
                        report.zstd_decompressed,
                        report.zstd_failed,
                        sink.total_blobs,
                        sink.total_bytes as f64 / (1024.0 * 1024.0),
                    );
                    job_tx
                        .send(DeliveryJob {
                            slot: cur_slot,
                            batch_path: bpath,
                            completed_tables: done_tables,
                            log_msg,
                        })
                        .map_err(|_| anyhow::anyhow!("delivery worker exited early"))?;
                    cur_slot = free_rx
                        .recv()
                        .map_err(|_| anyhow::anyhow!("delivery worker exited early"))?;
                    sink.switch_staged_dir(&staged_slots[cur_slot]);
                }
            }

            if !batch_records.is_empty() || !pending_tables.is_empty() {
                let bpath = if !batch_records.is_empty() {
                    seq_num += 1;
                    let p = write_outbox_batch_seq(&outbox_dir, seq_num, &batch_records)?;
                    batch_records.clear();
                    Some(p)
                } else {
                    None
                };
                let done_tables = std::mem::take(&mut pending_tables);
                let log_msg = format!(
                    "[ios-sync] final batch {} delivered: tables {}/{} (skipped {}), msgs {}, zstd_ok {}, zstd_fail {}, blobs {} ({:.1} MiB)",
                    seq_num,
                    total_tables,
                    total_tables,
                    report.tables_skipped,
                    report.messages_extracted,
                    report.zstd_decompressed,
                    report.zstd_failed,
                    sink.total_blobs,
                    sink.total_bytes as f64 / (1024.0 * 1024.0),
                );
                job_tx
                    .send(DeliveryJob {
                        slot: cur_slot,
                        batch_path: bpath,
                        completed_tables: done_tables,
                        log_msg,
                    })
                    .map_err(|_| anyhow::anyhow!("delivery worker exited early"))?;
            }
            Ok(())
        })();

        drop(job_tx);
        let consumer_res = consumer
            .join()
            .map_err(|_| anyhow::anyhow!("delivery worker thread panicked"))?;
        consumer_res.and_then(|d| {
            producer_res?;
            Ok(d)
        })
    })?;

    report.batches_delivered += delivered_in_pipeline;
    report.blobs_staged = sup_blobs + sink.total_blobs;
    report.blob_bytes_staged = sup_bytes + sink.total_bytes;
    Ok(report)
}

fn write_outbox_batch(outbox_dir: &Path, records: &[IngestRecord]) -> Result<PathBuf> {
    write_outbox_batch_seq(outbox_dir, 0, records)
}

fn write_outbox_batch_seq(
    outbox_dir: &Path,
    seq: usize,
    records: &[IngestRecord],
) -> Result<PathBuf> {
    let batch_path = outbox_dir.join(format!(
        "ios-batch-{:06}-{}-{}.jsonl",
        seq,
        now_ms(),
        std::process::id()
    ));
    let tmp = tempfile::NamedTempFile::new_in(outbox_dir)?;
    {
        let mut w = BufWriter::new(tmp.as_file());
        for rec in records {
            serde_json::to_writer(&mut w, rec)?;
            writeln!(w)?;
        }
        w.flush()?;
    }
    tmp.persist(&batch_path)?;
    Ok(batch_path)
}

fn rsync_staged_dir(staged_dir: &Path, ssh_host: &str, remote_root: &str) -> Result<()> {
    if staged_dir.is_dir() && dir_has_files(staged_dir) {
        let src_arg = format!("{}/", staged_dir.display());
        let dst_arg = format!("{ssh_host}:{}/incoming/", remote_root.trim_end_matches('/'));
        let status = Command::new("rsync")
            .args([
                "-a",
                "--size-only",
                "--partial-dir=.rsync-partial",
                "--compare-dest=../objects/",
                "--",
            ])
            .arg(&src_arg)
            .arg(&dst_arg)
            .status()
            .context("failed to execute `rsync`")?;
        if !status.success() {
            bail!("rsync exited with {status}; keeping local spool untouched for next retry");
        }
    }
    Ok(())
}

fn deliver_single_batch(
    batch_path: &Path,
    staged_dir: &Path,
    ssh_host: &str,
    remote_root: &str,
    remote_bin: &str,
    no_index: bool,
) -> Result<()> {
    rsync_staged_dir(staged_dir, ssh_host, remote_root)?;

    // Upload JSONL batch via `rsync -az` to `<remote_root>/incoming/_ios_batch.jsonl` so
    // `wx-db ingest <file>` reads it straight from local disk instead of going through the
    // slow `docker exec -i` stdin proxy.
    let remote_batch = format!(
        "{}/incoming/_ios_batch.jsonl",
        remote_root.trim_end_matches('/')
    );
    let remote_batch_dst = format!("{ssh_host}:{remote_batch}");
    let rstatus = Command::new("rsync")
        .args(["-az", "--"])
        .arg(batch_path)
        .arg(&remote_batch_dst)
        .status()
        .context("failed to execute `rsync` for JSONL batch")?;
    if !rstatus.success() {
        bail!(
            "rsync of JSONL batch {} exited with {rstatus}; keeping spool for retry",
            batch_path.display()
        );
    }

    let ingest_args = if no_index {
        "ingest --no-index"
    } else {
        "ingest"
    };
    let remote_cmd = format!(
        "{} --root {} {ingest_args} {} && rm -f {}",
        shell_single_quote(remote_bin),
        shell_single_quote(remote_root),
        shell_single_quote(&remote_batch),
        shell_single_quote(&remote_batch),
    );
    let status = Command::new("ssh")
        .args(["-T", "-o", "BatchMode=yes", "--", ssh_host, &remote_cmd])
        .status()
        .context("failed to execute `ssh`")?;
    if !status.success() {
        bail!(
            "remote ingest failed for {} ({status}); keeping remaining spool for retry",
            batch_path.display()
        );
    }
    fs::remove_file(batch_path)?;
    if staged_dir.is_dir() {
        let _ = fs::remove_dir_all(staged_dir);
        let _ = fs::create_dir_all(staged_dir);
    }
    Ok(())
}

fn deliver_spool_batches(
    outbox_dir: &Path,
    staged_dir: &Path,
    ssh_host: &str,
    remote_root: &str,
    remote_bin: &str,
    no_index: bool,
) -> Result<usize> {
    let mut batches: Vec<PathBuf> = fs::read_dir(outbox_dir)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    batches.sort();
    if batches.is_empty() {
        return Ok(0);
    }

    rsync_staged_dir(staged_dir, ssh_host, remote_root)?;

    let mut delivered = 0usize;
    let empty_stage = staged_dir.join(".empty-noop");
    for batch in &batches {
        deliver_single_batch(
            batch,
            &empty_stage,
            ssh_host,
            remote_root,
            remote_bin,
            no_index,
        )?;
        delivered += 1;
    }

    if staged_dir.is_dir() {
        let _ = fs::remove_dir_all(staged_dir);
        let _ = fs::create_dir_all(staged_dir);
    }
    Ok(delivered)
}

// ---------------------------------------------------------------------------
// Blob staging sinks (streaming, zero OOM for large videos/files)
// ---------------------------------------------------------------------------

trait BlobSink {
    fn stage_bytes(&mut self, bytes: &[u8]) -> Result<(String, u64)>;
    fn stage_file_streaming(&mut self, src: &Path) -> Result<(String, u64)>;
    fn batch_bytes(&self) -> u64 {
        0
    }
    fn reset_batch(&mut self) {}
    fn switch_staged_dir(&mut self, _dir: &Path) {}
}

struct StandaloneBlobSink {
    db_paths: crate::db::ArchivePaths,
    blobs_staged: usize,
    bytes_staged: u64,
}

impl BlobSink for StandaloneBlobSink {
    fn stage_bytes(&mut self, bytes: &[u8]) -> Result<(String, u64)> {
        let sha = objects::sha256_bytes(bytes);
        let dst = objects::object_path(&self.db_paths, &sha)?;
        let existed = dst.exists();
        let (sha, len) = objects::put_bytes(&self.db_paths, bytes)?;
        if !existed {
            self.blobs_staged += 1;
            self.bytes_staged += len;
        }
        Ok((sha, len))
    }

    fn stage_file_streaming(&mut self, src: &Path) -> Result<(String, u64)> {
        let (sha, len) = sha256_file_streaming(src)?;
        let dst = objects::object_path(&self.db_paths, &sha)?;
        if !dst.exists() {
            copy_atomic(src, &dst)?;
            self.blobs_staged += 1;
            self.bytes_staged += len;
        }
        Ok((sha, len))
    }
}

struct SpoolBlobSink {
    staged_dir: PathBuf,
    seen_in_batch: BTreeSet<String>,
    batch_bytes: u64,
    total_blobs: usize,
    total_bytes: u64,
}

impl SpoolBlobSink {
    fn new(staged_dir: &Path) -> Self {
        Self {
            staged_dir: staged_dir.to_path_buf(),
            seen_in_batch: BTreeSet::new(),
            batch_bytes: 0,
            total_blobs: 0,
            total_bytes: 0,
        }
    }

    fn switch_staged_dir(&mut self, dir: &Path) {
        self.staged_dir = dir.to_path_buf();
        self.seen_in_batch.clear();
        self.batch_bytes = 0;
    }

    fn dst_path(&self, sha: &str) -> PathBuf {
        self.staged_dir.join(&sha[..2]).join(sha)
    }
}

impl BlobSink for SpoolBlobSink {
    fn stage_bytes(&mut self, bytes: &[u8]) -> Result<(String, u64)> {
        let sha = objects::sha256_bytes(bytes);
        let len = bytes.len() as u64;
        if self.seen_in_batch.insert(sha.clone()) {
            let dst = self.dst_path(&sha);
            if !dst.exists() {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&dst, bytes)?;
                self.batch_bytes += len;
                self.total_blobs += 1;
                self.total_bytes += len;
            }
        }
        Ok((sha, len))
    }

    fn stage_file_streaming(&mut self, src: &Path) -> Result<(String, u64)> {
        let (sha, len) = sha256_file_streaming(src)?;
        if self.seen_in_batch.insert(sha.clone()) {
            let dst = self.dst_path(&sha);
            if !dst.exists() {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                clone_or_copy(src, &dst)?;
                self.batch_bytes += len;
                self.total_blobs += 1;
                self.total_bytes += len;
            }
        }
        Ok((sha, len))
    }

    fn batch_bytes(&self) -> u64 {
        self.batch_bytes
    }

    fn reset_batch(&mut self) {
        self.seen_in_batch.clear();
        self.batch_bytes = 0;
    }

    fn switch_staged_dir(&mut self, dir: &Path) {
        SpoolBlobSink::switch_staged_dir(self, dir);
    }
}

fn clone_or_copy(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(status) = Command::new("/bin/cp")
            .args(["-c", "--"])
            .arg(src)
            .arg(dst)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            if status.success() {
                return Ok(());
            }
        }
    }
    fs::copy(src, dst)?;
    Ok(())
}

fn sha256_file_streaming(path: &Path) -> Result<(String, u64)> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; STREAM_BUF_LEN];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn copy_atomic(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = dst.parent().unwrap_or(Path::new("."));
    let tmp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut r = BufReader::new(File::open(src)?);
        let mut w = BufWriter::new(tmp.as_file());
        io::copy(&mut r, &mut w)?;
        w.flush()?;
    }
    tmp.as_file().sync_all()?;
    let _ = tmp.persist_noclobber(dst);
    Ok(())
}

// ---------------------------------------------------------------------------
// Manifest.db indexing & WAL-safe SQLite opening
// ---------------------------------------------------------------------------

fn index_ios_backup(backup_dir: &Path, wxid: &str) -> Result<IosBackupIndex> {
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

    type DbPathTriple = (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>);
    let mut discovered_set: BTreeSet<String> = BTreeSet::new();
    let mut db_map: HashMap<String, DbPathTriple> = HashMap::new();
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

        // Track SQLite DBs (and companion -wal/-shm) under DB/, Brand/, wc/, Emoticon/DB/, session/.
        if matches_tracked_db_rel(sub) {
            if let Some(base) = sub.strip_suffix("-wal") {
                db_map.entry(base.to_string()).or_default().1 = Some(phys);
            } else if let Some(base) = sub.strip_suffix("-shm") {
                db_map.entry(base.to_string()).or_default().2 = Some(phys);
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

    for (rel_key, (db, wal, shm)) in db_map {
        let Some(db_path) = db else {
            continue;
        };
        let is_biz = rel_key == "Brand/BrandMsg.db";
        let entry = IosDbFiles {
            name: rel_key.clone(),
            is_biz,
            db: db_path,
            wal,
            shm,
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

fn open_ios_sqlite(files: &IosDbFiles, tmp_dir: &Path) -> Result<Connection> {
    if let Some(wal) = &files.wal {
        let safe_name = files.name.replace('/', "_");
        let stage = tmp_dir.join(&safe_name);
        if !stage.exists() {
            clone_or_copy(&files.db, &stage)?;
            clone_or_copy(wal, &tmp_dir.join(format!("{safe_name}-wal")))?;
            if let Some(shm) = &files.shm {
                let _ = clone_or_copy(shm, &tmp_dir.join(format!("{safe_name}-shm")));
            }
        }
        let conn = Connection::open(&stage)
            .with_context(|| format!("failed to open staged WAL DB {}", files.name))?;
        let _ = conn.execute_batch("PRAGMA temp_store = MEMORY;");
        return Ok(conn);
    }
    let conn = Connection::open_with_flags(&files.db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open {}", files.name))?;
    let _ = conn.execute_batch("PRAGMA temp_store = MEMORY;");
    Ok(conn)
}

fn list_ios_chat_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Chat_%' AND name NOT LIKE 'ChatExt%' ORDER BY name",
    )?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |r| r.get(0),
    )?;
    Ok(exists)
}

fn column_exists(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let name: String = r.get(1)?;
        if name.eq_ignore_ascii_case(col) {
            return Ok(true);
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Contacts, tags, OpenIM, & group notices (`WCDB_Contact.sqlite`)
// ---------------------------------------------------------------------------

fn load_ios_contacts(
    idx: &IosBackupIndex,
    tmp_dir: &Path,
) -> Result<(Vec<IngestRecord>, HashMap<String, String>)> {
    let mut records = Vec::new();
    let mut md5_to_handle = HashMap::new();
    let Some(cdb) = &idx.contact_db else {
        return Ok((records, md5_to_handle));
    };
    let conn = open_ios_sqlite(cdb, tmp_dir)?;

    // 1. Load contact labels (ContactTagTable + ContactTagRelationTable).
    let mut tag_names: HashMap<i64, String> = HashMap::new();
    let mut user_tags: HashMap<String, Vec<String>> = HashMap::new();
    if table_exists(&conn, "ContactTagTable")? && table_exists(&conn, "ContactTagRelationTable")? {
        let mut st = conn.prepare("SELECT uiID, nsName FROM ContactTagTable")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let name: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            if id > 0 && !name.trim().is_empty() {
                tag_names.insert(id, name.trim().to_string());
            }
        }
        let mut st = conn.prepare("SELECT uiID, userName FROM ContactTagRelationTable")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let uname: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            if id > 0 && !uname.is_empty() {
                if let Some(tname) = tag_names.get(&id) {
                    let list = user_tags.entry(uname).or_default();
                    if !list.contains(tname) {
                        list.push(tname.clone());
                    }
                }
            }
        }
    }

    // 2. Load group pinned/top messages (ChatRoomTopMsg) as group announcement fallback.
    let mut room_top_notice: HashMap<String, (String, Option<String>, Option<i64>)> =
        HashMap::new();
    if table_exists(&conn, "ChatRoomTopMsg")? {
        let mut st = conn.prepare(
            "SELECT userName, opUserName, exposureTime, msgSummary
             FROM ChatRoomTopMsg
             WHERE COALESCE(isRevoke, 0) = 0 AND msgSummary IS NOT NULL
             ORDER BY exposureTime DESC",
        )?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let room: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            let editor: Option<String> = r.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty());
            let ts: Option<i64> = r.get::<_, Option<i64>>(2)?.filter(|&t| t > 0);
            let summary: String = r.get::<_, Option<String>>(3)?.unwrap_or_default();
            let s = summary.trim();
            if !room.is_empty() && !s.is_empty() {
                room_top_notice
                    .entry(room)
                    .or_insert_with(|| (s.to_string(), editor, ts));
            }
        }
    }

    // 3. Scan both `Friend` and `OpenIMContact` (WeCom contacts).
    for table in ["Friend", "OpenIMContact"] {
        if !table_exists(&conn, table)? {
            continue;
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT userName, dbContactRemark, dbContactChatRoom, dbContactProfile FROM \"{table}\""
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let username: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            if username.is_empty() {
                continue;
            }
            md5_to_handle.insert(md5_hex(&username), username.clone());

            let remark_blob: Option<Vec<u8>> = r.get(1).ok().flatten();
            let room_blob: Option<Vec<u8>> = r.get(2).ok().flatten();
            let profile_blob: Option<Vec<u8>> = r.get(3).ok().flatten();

            let (nickname, alias_id, remark) = remark_blob
                .as_deref()
                .map(parse_ios_contact_remark)
                .unwrap_or_default();
            let (signature, region) = profile_blob
                .as_deref()
                .map(parse_ios_contact_profile)
                .unwrap_or_default();

            let is_room = username.ends_with("@chatroom") || username.ends_with("@im.chatroom");
            let kind = if is_room {
                "group"
            } else if username.starts_with("gh_") {
                "official"
            } else {
                "person"
            };

            let mut owner = None;
            let mut room_nicknames = Vec::new();
            if is_room {
                if let Some(rb) = room_blob.as_deref() {
                    let (member_list, parsed_owner, xml_members) = parse_ios_chatroom_blob(rb);
                    owner = parsed_owner;
                    let mut members_out = Vec::new();
                    let mut seen = BTreeSet::new();
                    for (m_handle, m_disp) in xml_members {
                        if !m_disp.is_empty() {
                            room_nicknames.push((m_handle.clone(), m_disp.clone()));
                        }
                        if seen.insert(m_handle.clone()) {
                            members_out.push((m_handle, (!m_disp.is_empty()).then_some(m_disp)));
                        }
                    }
                    for m_handle in member_list {
                        if seen.insert(m_handle.clone()) {
                            members_out.push((m_handle, None));
                        }
                    }
                    if !members_out.is_empty() {
                        records.push(IngestRecord::RoomMembers(RoomMembersInput {
                            room_id: username.clone(),
                            members: members_out,
                        }));
                    }
                }
            }

            let labels_json = user_tags
                .get(&username)
                .filter(|v| !v.is_empty())
                .and_then(|v| serde_json::to_string(v).ok());

            let (announcement, announcement_editor, announcement_ts) = if is_room {
                match room_top_notice.get(&username) {
                    Some((txt, ed, ts)) => (Some(txt.clone()), ed.clone(), *ts),
                    None => (None, None, None),
                }
            } else {
                (None, None, None)
            };

            records.push(IngestRecord::Contact(ContactInput {
                handle: username,
                kind: kind.to_string(),
                alias_id,
                nickname,
                remark,
                avatar_sha256: None,
                announcement,
                announcement_editor,
                announcement_ts,
                owner,
                signature,
                region,
                labels_json,
                extra_json: None,
                room_nicknames,
                raw_json: None,
            }));
        }
    }

    Ok((records, md5_to_handle))
}

// ---------------------------------------------------------------------------
// Extras: Moments (`wc005_008.db`), Emoticons (`Emoticon.sqlite`), Sessions (`session.db`)
// ---------------------------------------------------------------------------

fn load_ios_extras(
    idx: &IosBackupIndex,
    tmp_dir: &Path,
) -> Result<(Vec<IngestRecord>, usize, usize, usize)> {
    let mut records = Vec::new();
    let moments_cnt = load_ios_moments(idx, tmp_dir, &mut records)?;
    let emoticons_cnt = load_ios_emoticons(idx, tmp_dir, &mut records)?;
    let sessions_cnt = load_ios_sessions(idx, tmp_dir, &mut records)?;
    Ok((records, moments_cnt, emoticons_cnt, sessions_cnt))
}

fn load_ios_moments(
    idx: &IosBackupIndex,
    tmp_dir: &Path,
    out: &mut Vec<IngestRecord>,
) -> Result<usize> {
    let Some(mdb) = &idx.moments_db else {
        return Ok(0);
    };
    let conn = open_ios_sqlite(mdb, tmp_dir)?;
    let mut st = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND (name LIKE 'MyWC%' OR name LIKE 'timeline%') ORDER BY name",
    )?;
    let tables: Vec<String> = st
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut seen_tids: BTreeSet<String> = BTreeSet::new();
    let mut count = 0usize;
    for t in tables {
        if !column_exists(&conn, &t, "Buffer")? {
            continue;
        }
        let mut q = conn.prepare(&format!(
            "SELECT Buffer FROM \"{t}\" WHERE Buffer IS NOT NULL"
        ))?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let Some(buf) = r.get::<_, Option<Vec<u8>>>(0).ok().flatten() else {
                continue;
            };
            let Some(moment) = parse_ios_moment_proto(&buf) else {
                continue;
            };
            if !seen_tids.insert(moment.tid.clone()) {
                continue;
            }
            if let Some(url) = &moment.link_url {
                if let Some((canonical_key, _canon, fetch_url)) = normalize_article_url(url) {
                    if canonical_key.starts_with("mp:") {
                        out.push(IngestRecord::Article(ArticleInput {
                            canonical_key,
                            publisher_id: "moments".into(),
                            publisher_name: None,
                            title: moment.link_title.clone(),
                            author: None,
                            published_ts: Some(moment.posted_ts),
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
            out.push(IngestRecord::Moment(moment));
            count += 1;
        }
    }
    Ok(count)
}

fn parse_ios_moment_proto(buf: &[u8]) -> Option<MomentInput> {
    let mut tid = String::new();
    let mut author = String::new();
    let mut posted_ts: i64 = 0;
    let mut text = String::new();
    let mut location = None;
    let mut link_title = None;
    let mut link_url = None;
    let mut media_items: Vec<MomentMedia> = Vec::new();
    let mut likes: Vec<MomentLike> = Vec::new();
    let mut comments: Vec<MomentComment> = Vec::new();

    for (tag, val) in proto_fields(buf) {
        match (tag, val) {
            (2, ProtoVal::Bytes(b)) => {
                if let Ok(s) = std::str::from_utf8(b) {
                    tid = s.trim().to_string();
                }
            }
            (5, ProtoVal::Bytes(b)) => {
                if let Ok(s) = std::str::from_utf8(b) {
                    author = s.trim().to_string();
                }
            }
            (7, ProtoVal::Varint(v)) => {
                posted_ts = v as i64;
            }
            (23, ProtoVal::Bytes(b)) => {
                if let Ok(s) = std::str::from_utf8(b) {
                    text = s.to_string();
                }
            }
            (13, ProtoVal::Bytes(b)) => {
                for item in iter_len_prefixed_items(b) {
                    let mut u = String::new();
                    let mut nick = String::new();
                    for (ct, cv) in proto_fields(item) {
                        if let ProtoVal::Bytes(cb) = cv {
                            if let Ok(s) = std::str::from_utf8(cb) {
                                match ct {
                                    3 => u = s.to_string(),
                                    4 => nick = s.to_string(),
                                    _ => {}
                                }
                            }
                        }
                    }
                    if !u.is_empty() {
                        likes.push(MomentLike {
                            username: u,
                            nickname: nick,
                        });
                    }
                }
            }
            (15, ProtoVal::Bytes(b)) => {
                for item in iter_len_prefixed_items(b) {
                    let mut u = String::new();
                    let mut nick = String::new();
                    let mut content = String::new();
                    let mut ts = 0i64;
                    let mut ref_id = None;
                    for (ct, cv) in proto_fields(item) {
                        match (ct, cv) {
                            (3, ProtoVal::Bytes(cb)) => {
                                if let Ok(s) = std::str::from_utf8(cb) {
                                    u = s.to_string();
                                }
                            }
                            (4, ProtoVal::Bytes(cb)) => {
                                if let Ok(s) = std::str::from_utf8(cb) {
                                    nick = s.to_string();
                                }
                            }
                            (5, ProtoVal::Bytes(cb)) => {
                                if let Ok(s) = std::str::from_utf8(cb) {
                                    content = s.to_string();
                                }
                            }
                            (8, ProtoVal::Varint(v)) => ts = v as i64,
                            (12, ProtoVal::Bytes(cb)) => {
                                if let Ok(s) = std::str::from_utf8(cb) {
                                    if !s.trim().is_empty() {
                                        ref_id = Some(s.trim().to_string());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if !u.is_empty() && !content.is_empty() {
                        comments.push(MomentComment {
                            username: u,
                            nickname: nick,
                            content,
                            ts,
                            ref_id,
                        });
                    }
                }
            }
            (18, ProtoVal::Bytes(b)) => {
                for (ct, cv) in proto_fields(b) {
                    match (ct, cv) {
                        (1, ProtoVal::Bytes(cb)) => {
                            if let Ok(s) = std::str::from_utf8(cb) {
                                if !s.trim().is_empty() {
                                    link_title = Some(s.trim().to_string());
                                }
                            }
                        }
                        (8, ProtoVal::Bytes(cb)) => {
                            if let Ok(s) = std::str::from_utf8(cb) {
                                if s.starts_with("http://") || s.starts_with("https://") {
                                    link_url = Some(s.trim().to_string());
                                }
                            }
                        }
                        (11, ProtoVal::Bytes(cb)) => {
                            for mitem in iter_len_prefixed_items(cb) {
                                let mut mtype = 1u64;
                                let mut url = None;
                                let mut md5 = None;
                                let mut thumb_url = None;
                                for (mt, mv) in proto_fields(mitem) {
                                    match (mt, mv) {
                                        (3, ProtoVal::Varint(v)) => mtype = v,
                                        (13, ProtoVal::Bytes(ub)) => {
                                            for (ut, uv) in proto_fields(ub) {
                                                if let ProtoVal::Bytes(s) = uv {
                                                    if let Ok(st) = std::str::from_utf8(s) {
                                                        match ut {
                                                            1 if !st.is_empty() => {
                                                                url = Some(st.to_string())
                                                            }
                                                            3 if !st.is_empty() => {
                                                                md5 = Some(st.to_string())
                                                            }
                                                            _ => {}
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        (12, ProtoVal::Bytes(tb)) => {
                                            if let Some(first) =
                                                iter_len_prefixed_items(tb).into_iter().next()
                                            {
                                                for (ut, uv) in proto_fields(first) {
                                                    if ut == 1 {
                                                        if let ProtoVal::Bytes(s) = uv {
                                                            if let Ok(st) = std::str::from_utf8(s) {
                                                                if !st.is_empty() {
                                                                    thumb_url =
                                                                        Some(st.to_string());
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                if url.is_some() || thumb_url.is_some() {
                                    let kind = if matches!(mtype, 4 | 6) {
                                        "video"
                                    } else {
                                        "image"
                                    };
                                    media_items.push(MomentMedia {
                                        kind: kind.to_string(),
                                        blob_sha256: None,
                                        url,
                                        thumb_url,
                                        md5,
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            (39, ProtoVal::Bytes(b)) => {
                let mut city = None;
                let mut poi = None;
                for (lt, lv) in proto_fields(b) {
                    if let ProtoVal::Bytes(lb) = lv {
                        if let Ok(s) = std::str::from_utf8(lb) {
                            let s = s.trim();
                            if !s.is_empty() {
                                match lt {
                                    1 => city = Some(s.to_string()),
                                    4 => poi = Some(s.to_string()),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                let parts: Vec<&str> = [city.as_deref(), poi.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect();
                if !parts.is_empty() {
                    location = Some(parts.join(" · "));
                }
            }
            _ => {}
        }
    }

    if tid.is_empty() || author.is_empty() {
        return None;
    }

    Some(MomentInput {
        tid,
        author,
        posted_ts,
        text,
        location,
        link_title,
        link_url,
        media_json: (!media_items.is_empty())
            .then(|| serde_json::to_string(&media_items).unwrap_or_default()),
        likes_json: (!likes.is_empty()).then(|| serde_json::to_string(&likes).unwrap_or_default()),
        comments_json: (!comments.is_empty())
            .then(|| serde_json::to_string(&comments).unwrap_or_default()),
        raw_xml: String::new(),
    })
}

fn iter_len_prefixed_items(mut buf: &[u8]) -> Vec<&[u8]> {
    let mut items = Vec::new();
    while !buf.is_empty() {
        let Some((len, rest)) = read_varint(buf) else {
            break;
        };
        let len = len as usize;
        if len == 0 || rest.len() < len {
            break;
        }
        items.push(&rest[..len]);
        buf = &rest[len..];
    }
    items
}

fn load_ios_emoticons(
    idx: &IosBackupIndex,
    tmp_dir: &Path,
    out: &mut Vec<IngestRecord>,
) -> Result<usize> {
    let Some(edb) = &idx.emoticon_db else {
        return Ok(0);
    };
    let conn = open_ios_sqlite(edb, tmp_dir)?;
    let mut count = 0usize;

    if table_exists(&conn, "EmoticonPackage05")? {
        let mut st = conn.prepare(
            "SELECT EmoticonPackageId, EmoticonPackageName, EmoticonPackageIconUrl, EmoticonPackagePannelUrl, EmoticonPackageInstallTime
             FROM EmoticonPackage05",
        )?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let pid: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            if pid.is_empty() {
                continue;
            }
            out.push(IngestRecord::EmoticonPackage(EmoticonPackageInput {
                package_id: pid,
                name: r.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
                author: None,
                introduction: None,
                copyright: None,
                icon_url: r.get::<_, Option<String>>(2)?.filter(|s| !s.is_empty()),
                panel_url: r.get::<_, Option<String>>(3)?.filter(|s| !s.is_empty()),
                install_ts: r.get::<_, Option<i64>>(4)?.filter(|&t| t > 0),
            }));
        }
    }

    if table_exists(&conn, "Emoticon1")? {
        let mut st =
            conn.prepare("SELECT MD5, Type, ConStrRes1, ConStrRes2, Message FROM Emoticon1")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let md5: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            if md5.len() != 32 || !md5.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let etype: Option<i64> = r.get(1).ok().flatten();
            let meta_json: Option<String> = r.get(2).ok().flatten();
            let pkg_id: Option<String> = r.get::<_, Option<String>>(3)?.filter(|s| !s.is_empty());
            let caption: Option<String> = r.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty());

            let mut cdn_url = None;
            let mut thumb_url = None;
            let mut encrypt_url = None;
            let mut aes_key = None;
            if let Some(j) = meta_json.as_deref() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(j) {
                    cdn_url = v
                        .get("cdnUrl")
                        .or_else(|| v.get("cdn_url"))
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    thumb_url = v
                        .get("thumbUrl")
                        .or_else(|| v.get("thumb_url"))
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    encrypt_url = v
                        .get("encryptUrl")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    aes_key = v
                        .get("aesKey")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }

            out.push(IngestRecord::Emoticon(EmoticonInput {
                md5: md5.to_ascii_lowercase(),
                package_id: pkg_id,
                caption,
                emoticon_type: etype,
                blob_sha256: None,
                cdn_url,
                thumb_url,
                encrypt_url,
                aes_key,
            }));
            count += 1;
        }
    }

    Ok(count)
}

fn load_ios_sessions(
    idx: &IosBackupIndex,
    tmp_dir: &Path,
    out: &mut Vec<IngestRecord>,
) -> Result<usize> {
    let Some(sdb) = &idx.session_db else {
        return Ok(0);
    };
    let conn = open_ios_sqlite(sdb, tmp_dir)?;
    if !table_exists(&conn, "SessionAbstract")? {
        return Ok(0);
    }
    let mut st = conn.prepare(
        "SELECT UsrName, CreateTime, ConIntRes1 FROM SessionAbstract WHERE UsrName IS NOT NULL",
    )?;
    let mut rows = st.query([])?;
    let mut count = 0usize;
    while let Some(r) = rows.next()? {
        let room_id: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
        if room_id.is_empty() {
            continue;
        }
        let create_time: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(0);
        let flag1: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
        // On iOS WeChat, pinned sessions have a future-shifted CreateTime or ConIntRes1 flag.
        let pinned_ts = if flag1 > 1 {
            Some(flag1)
        } else if create_time > 1_900_000_000 {
            Some(create_time)
        } else {
            None
        };
        if pinned_ts.is_some() {
            out.push(IngestRecord::SessionMeta(SessionMetaInput {
                room_id,
                pinned_ts,
                is_hidden: false,
                draft: None,
            }));
            count += 1;
        }
    }
    Ok(count)
}

fn parse_ios_contact_remark(buf: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
    let mut nickname = None;
    let mut alias_id = None;
    let mut remark = None;
    for (tag, val) in proto_fields(buf) {
        let ProtoVal::Bytes(b) = val else { continue };
        let Ok(s) = std::str::from_utf8(b) else {
            continue;
        };
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        match tag {
            1 => nickname = Some(s.to_string()),
            2 => alias_id = Some(s.to_string()),
            3 => remark = Some(s.to_string()),
            _ => {}
        }
    }
    (nickname, alias_id, remark)
}

fn parse_ios_contact_profile(buf: &[u8]) -> (Option<String>, Option<String>) {
    let mut country = None;
    let mut province = None;
    let mut city = None;
    let mut signature = None;
    for (tag, val) in proto_fields(buf) {
        let ProtoVal::Bytes(b) = val else { continue };
        let Ok(s) = std::str::from_utf8(b) else {
            continue;
        };
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        match tag {
            2 => country = Some(s.to_string()),
            3 => province = Some(s.to_string()),
            4 => city = Some(s.to_string()),
            5 => signature = Some(s.to_string()),
            _ => {}
        }
    }
    let parts: Vec<&str> = [country.as_deref(), province.as_deref(), city.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    let region = (!parts.is_empty()).then(|| parts.join(" "));
    (signature, region)
}

fn parse_ios_chatroom_blob(buf: &[u8]) -> (Vec<String>, Option<String>, Vec<(String, String)>) {
    let mut member_list = Vec::new();
    let mut owner = None;
    let mut xml_members = Vec::new();
    for (tag, val) in proto_fields(buf) {
        let ProtoVal::Bytes(b) = val else { continue };
        let Ok(s) = std::str::from_utf8(b) else {
            continue;
        };
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        match tag {
            1 => {
                member_list = s
                    .split(';')
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            2 => owner = Some(s.to_string()),
            6 if s.contains("<RoomData") || s.contains("<Member") => {
                xml_members = parse_room_data_xml(s);
            }
            _ => {}
        }
    }
    (member_list, owner, xml_members)
}

fn parse_room_data_xml(xml: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut cur_user: Option<String> = None;
    let mut cur_disp = String::new();
    let mut in_disp = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.name();
                if name.as_ref().eq_ignore_ascii_case(b"Member") {
                    cur_user = None;
                    cur_disp.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref().eq_ignore_ascii_case(b"UserName") {
                            if let Ok(v) = attr.unescape_value() {
                                cur_user = Some(v.into_owned());
                            }
                        }
                    }
                } else if name.as_ref().eq_ignore_ascii_case(b"DisplayName") {
                    in_disp = true;
                }
            }
            Ok(Event::Text(t)) if in_disp => {
                if let Ok(v) = t.unescape() {
                    cur_disp.push_str(&v);
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                if name.as_ref().eq_ignore_ascii_case(b"DisplayName") {
                    in_disp = false;
                } else if name.as_ref().eq_ignore_ascii_case(b"Member") {
                    if let Some(u) = cur_user.take() {
                        out.push((u, cur_disp.trim().to_string()));
                    }
                    cur_disp.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

// ---------------------------------------------------------------------------
// Message & media extraction (`message_*.sqlite` & `BrandMsg.db` -> `Chat_<md5>`)
// ---------------------------------------------------------------------------

type FlushCallback<'a> = dyn FnMut(&mut Vec<IngestRecord>, &mut dyn BlobSink) -> Result<()> + 'a;

#[derive(Default)]
struct TableExtractStats {
    messages: usize,
    zstd_ok: usize,
    zstd_fail: usize,
    live_videos: usize,
}

#[allow(clippy::too_many_arguments)]
fn extract_ios_chat_table(
    conn: &Connection,
    table: &str,
    room_id: &str,
    room_md5: &str,
    db_is_biz: bool,
    self_wxid: &str,
    source_batch: &str,
    since_ts: Option<i64>,
    idx: &IosBackupIndex,
    dict_pool: &ZstdDictPool,
    sink: &mut dyn BlobSink,
    out: &mut Vec<IngestRecord>,
    batch_record_limit: usize,
    batch_byte_limit: u64,
    on_flush: &mut FlushCallback<'_>,
) -> Result<TableExtractStats> {
    let has_ct = column_exists(conn, table, "WCDB_CT_Message")?;
    let ct_col = if has_ct { "WCDB_CT_Message" } else { "0" };
    let sql = if let Some(since) = since_ts {
        format!(
            "SELECT CreateTime, Des, MesLocalID, Message, MesSvrID, Type, {ct_col}
             FROM \"{table}\"
             WHERE CreateTime >= {since}
             ORDER BY CreateTime ASC, MesLocalID ASC"
        )
    } else {
        format!(
            "SELECT CreateTime, Des, MesLocalID, Message, MesSvrID, Type, {ct_col}
             FROM \"{table}\"
             ORDER BY CreateTime ASC, MesLocalID ASC"
        )
    };

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    let empty_captions = HashMap::new();
    let is_biz = db_is_biz || room_id.starts_with("gh_") || room_id == "notifymessage";
    let mut stats = TableExtractStats::default();

    while let Some(r) = rows.next()? {
        let create_time: i64 = r.get::<_, Option<i64>>(0)?.unwrap_or(0);
        let des: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(1);
        let local_id: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
        let server_id: i64 = r.get::<_, Option<i64>>(4)?.unwrap_or(0);
        let msg_type: i64 = r.get::<_, Option<i64>>(5)?.unwrap_or(0);
        let wcdb_ct: i64 = r.get::<_, Option<i64>>(6)?.unwrap_or(0);

        let content_raw = match r.get_ref(3)? {
            rusqlite::types::ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
            rusqlite::types::ValueRef::Blob(b) => {
                if (wcdb_ct != 0 || b.starts_with(&ZSTD_FRAME_MAGIC))
                    && b.starts_with(&ZSTD_FRAME_MAGIC)
                {
                    match dict_pool.decompress(b) {
                        Ok(dec) => {
                            stats.zstd_ok += 1;
                            String::from_utf8_lossy(&dec).into_owned()
                        }
                        Err(_) => {
                            stats.zstd_fail += 1;
                            String::new()
                        }
                    }
                } else {
                    String::from_utf8_lossy(b).into_owned()
                }
            }
            _ => String::new(),
        };

        let mut outgoing = des == 0;
        let is_group = room_id.ends_with("@chatroom") || room_id.ends_with("@im.chatroom");
        let (mut sender, body_raw) = if outgoing {
            (self_wxid.to_string(), content_raw)
        } else if is_group {
            if let Some((s, rest)) = content_raw.split_once(":\n") {
                if !s.is_empty() && !s.contains('<') && s.len() < 128 {
                    (s.to_string(), rest.to_string())
                } else {
                    (room_id.to_string(), content_raw)
                }
            } else {
                (room_id.to_string(), content_raw)
            }
        } else {
            (room_id.to_string(), content_raw)
        };

        if is_group && sender == room_id && msg_type == 43 {
            if let Some(from_u) = rich::extract_xml_attr(&body_raw, "fromusername") {
                if !from_u.ends_with("@chatroom") {
                    outgoing = !self_wxid.is_empty() && from_u == self_wxid;
                    sender = from_u;
                }
            }
        }

        let sub_type = if msg_type == 49 {
            extract_appmsg_type(&body_raw).unwrap_or(0)
        } else {
            0
        };

        let source_key = format!("{source_batch}:{room_id}:{local_id}");
        let msg_key = if server_id > 0 {
            format!("srv:{room_id}:{server_id}")
        } else {
            format!("loc:{source_key}")
        };
        let sort_seq = create_time
            .saturating_mul(1000)
            .saturating_add(local_id.rem_euclid(1000));

        let mut attachments = Vec::new();
        let mut reply_to_key = None;
        let mut forwarded_json = None;
        let mut recall_target_server_id = None;
        let mut recalled = false;
        let mut clean_text = body_raw.clone();

        if matches!(msg_type, 10000 | 10002) {
            if let Some(target) = extract_recall_newmsgid(&body_raw) {
                recall_target_server_id = Some(target);
                if server_id <= 0 || target == server_id {
                    recalled = true;
                }
                out.push(IngestRecord::Recall {
                    room_id: room_id.to_string(),
                    target_server_id: target,
                });
            }
        }

        if msg_type == 34 {
            clean_text.clear();
            if let Some(aud_path) = idx.voices.get(&(room_md5.to_string(), local_id)) {
                if let Ok((sha, len)) = sink.stage_file_streaming(aud_path) {
                    if len > 0 {
                        attachments.push(AttachmentInput {
                            slot: "main".into(),
                            role: "voice".into(),
                            quality: "original".into(),
                            blob_sha256: Some(sha),
                            thumb_sha256: None,
                            bytes: Some(len),
                            mime: Some("audio/silk".into()),
                            filename: None,
                            duration_ms: None,
                            width: None,
                            height: None,
                        });
                    }
                }
            }
        }

        if msg_type == 3 {
            clean_text.clear();
            if let Some(img) = idx.images.get(&(room_md5.to_string(), local_id)) {
                if let Some(att) = stage_ios_image(img, sink) {
                    attachments.push(att);
                }
                if let Some(lv) = stage_ios_live_video(img, sink) {
                    attachments.push(lv);
                    stats.live_videos += 1;
                }
            }
        }

        if msg_type == 43 {
            clean_text.clear();
            if let Some(vid) = idx.videos.get(&(room_md5.to_string(), local_id)) {
                if let Some(att) = stage_ios_video(vid, sink) {
                    attachments.push(att);
                }
            }
        }

        if msg_type == 49 {
            if sub_type == 6 {
                let title = extract_appmsg_title(&body_raw);
                if let Some(ref t) = title {
                    clean_text = t.clone();
                }
                if let Some(cands) = idx.files.get(&(room_md5.to_string(), local_id)) {
                    let chosen = title
                        .as_deref()
                        .and_then(|t| cands.iter().find(|(name, _)| name == t))
                        .or_else(|| cands.first());
                    if let Some((fname, fpath)) = chosen {
                        if let Ok((sha, len)) = sink.stage_file_streaming(fpath) {
                            attachments.push(AttachmentInput {
                                slot: "main".into(),
                                role: "file".into(),
                                quality: "original".into(),
                                blob_sha256: Some(sha),
                                thumb_sha256: None,
                                bytes: Some(len),
                                mime: None,
                                filename: Some(title.unwrap_or_else(|| fname.clone())),
                                duration_ms: None,
                                width: None,
                                height: None,
                            });
                        }
                    }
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
                // Stage nested forwarded media from `OpenData/<room_md5>/<local_id>/*.record_*`.
                if let Some(rmedia) = idx.record_media.get(&(room_md5.to_string(), local_id)) {
                    stage_ios_record_media(rmedia, sink, &mut attachments);
                }
            }

            if is_biz || sub_type == 5 {
                for item in extract_push_articles(&body_raw) {
                    out.push(IngestRecord::Article(ArticleInput {
                        canonical_key: item.canonical_key,
                        publisher_id: room_id.to_string(),
                        publisher_name: None,
                        title: item.title,
                        author: item.author,
                        published_ts: item.pub_time.or(Some(create_time)),
                        canonical_url: item.fetch_url,
                        capture_state: "pending".into(),
                        html_sha256: None,
                        body_text: String::new(),
                        assets: BTreeMap::new(),
                        force: false,
                        ref_msg_key: Some(msg_key.clone()),
                        ref_item_index: item.item_index,
                    }));
                }
            }
        }

        if !(msg_type == 49 && matches!(sub_type, 6 | 19 | 57)) {
            let parsed = rich::parse_rich_message(msg_type, sub_type, &body_raw, &empty_captions);
            if let Some(readable) = parsed.readable_text {
                clean_text = readable;
            }
        }

        let raw_json = serde_json::json!({
            "source": "ios_backup",
            "local_id": local_id,
            "server_id": server_id,
            "msg_type": msg_type,
            "sub_type": sub_type,
            "content": body_raw,
        })
        .to_string();

        out.push(IngestRecord::Message(MessageInput {
            msg_key,
            source_key: Some(source_key),
            room_id: room_id.to_string(),
            sender,
            server_id: (server_id > 0).then_some(server_id),
            msg_type,
            sub_type,
            sent_ts: create_time,
            sort_seq,
            outgoing,
            recalled,
            text: clean_text,
            reply_to_key,
            forwarded_json,
            recall_target_server_id,
            raw_json,
            attachments,
        }));
        stats.messages += 1;

        if out.len() >= batch_record_limit || sink.batch_bytes() >= batch_byte_limit {
            on_flush(out, sink)?;
            sink.reset_batch();
        }
    }

    Ok(stats)
}

fn stage_ios_record_media(
    rmedia: &[IosRecordMedia],
    sink: &mut dyn BlobSink,
    attachments: &mut Vec<AttachmentInput>,
) {
    // Group by stem so `.record_dat` (original) and `.record_thumb` pair into one attachment slot.
    let mut by_stem: BTreeMap<&str, (Option<&Path>, Option<&Path>)> = BTreeMap::new();
    for item in rmedia {
        let e = by_stem.entry(item.stem.as_str()).or_default();
        if item.is_thumb {
            if e.1.is_none() {
                e.1 = Some(&item.path);
            }
        } else if e.0.is_none() {
            e.0 = Some(&item.path);
        }
    }

    for (i, (stem, (dat_path, thumb_path))) in by_stem.into_iter().enumerate() {
        let slot = format!("fwd_{i}");
        let thumb_sha = thumb_path.and_then(|tp| {
            let raw = fs::read(tp).ok()?;
            let (decoded, _mime) = decode_dat(&raw, None, None).ok()?;
            sink.stage_bytes(&decoded).ok().map(|(s, _)| s)
        });

        if let Some(dp) = dat_path {
            if let Ok(raw) = fs::read(dp) {
                if let Ok((decoded, mime)) = decode_dat(&raw, None, None) {
                    if let Ok((sha, len)) = sink.stage_bytes(&decoded) {
                        attachments.push(AttachmentInput {
                            slot,
                            role: "image".into(),
                            quality: "original".into(),
                            blob_sha256: Some(sha),
                            thumb_sha256: thumb_sha,
                            bytes: Some(len),
                            mime: Some(mime.to_string()),
                            filename: Some(stem.to_string()),
                            duration_ms: None,
                            width: None,
                            height: None,
                        });
                        continue;
                    }
                }
            }
            if let Ok((sha, len)) = sink.stage_file_streaming(dp) {
                if len > 0 {
                    attachments.push(AttachmentInput {
                        slot,
                        role: "file".into(),
                        quality: "original".into(),
                        blob_sha256: Some(sha),
                        thumb_sha256: thumb_sha,
                        bytes: Some(len),
                        mime: None,
                        filename: Some(stem.to_string()),
                        duration_ms: None,
                        width: None,
                        height: None,
                    });
                    continue;
                }
            }
        }

        if let Some(t_sha) = thumb_sha {
            let t_len = thumb_path
                .and_then(|p| fs::metadata(p).ok())
                .map(|m| m.len());
            attachments.push(AttachmentInput {
                slot,
                role: "image".into(),
                quality: "thumb".into(),
                blob_sha256: Some(t_sha.clone()),
                thumb_sha256: Some(t_sha),
                bytes: t_len,
                mime: Some("image/jpeg".into()),
                filename: Some(stem.to_string()),
                duration_ms: None,
                width: None,
                height: None,
            });
        }
    }
}

fn stage_ios_live_video(img: &IosImagePaths, sink: &mut dyn BlobSink) -> Option<AttachmentInput> {
    let vp = img.live_video.as_ref()?;
    let (sha, len) = sink.stage_file_streaming(vp).ok()?;
    if len == 0 {
        return None;
    }
    Some(AttachmentInput {
        slot: "main_live_video".into(),
        role: "live_video".into(),
        quality: "original".into(),
        blob_sha256: Some(sha),
        thumb_sha256: None,
        bytes: Some(len),
        mime: Some("video/mp4".into()),
        filename: vp
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string),
        duration_ms: None,
        width: None,
        height: None,
    })
}

// ---------------------------------------------------------------------------
// Supplemental: BrandTimeline, MM.sqlite transfers/red-envelopes, Hello_*
// friend requests, and Live Photo companion video backfill
// ---------------------------------------------------------------------------

struct IosSupplementalOutput {
    records: Vec<IngestRecord>,
    brand_timeline: usize,
    transfers: usize,
    friend_requests: usize,
    live_videos: usize,
}

#[allow(clippy::too_many_arguments)]
fn load_ios_supplemental(
    idx: &IosBackupIndex,
    tmp_dir: &Path,
    self_wxid: &str,
    state: &IosImportState,
    force: bool,
    md5_to_handle: &HashMap<String, String>,
    dict_pool: &ZstdDictPool,
    sink: &mut dyn BlobSink,
) -> Result<IosSupplementalOutput> {
    let mut records = Vec::new();
    let brand_timeline = load_ios_brand_timeline(idx, tmp_dir, &state.source_batch, &mut records)?;
    let transfers = load_ios_transfers_from_mm(idx, tmp_dir, self_wxid, &mut records)?;
    let friend_requests = load_ios_friend_requests(idx, tmp_dir, &mut records)?;
    let live_videos = if force {
        0
    } else {
        backfill_ios_live_photos(
            idx,
            tmp_dir,
            self_wxid,
            state,
            md5_to_handle,
            dict_pool,
            sink,
            &mut records,
        )?
    };
    Ok(IosSupplementalOutput {
        records,
        brand_timeline,
        transfers,
        friend_requests,
        live_videos,
    })
}

fn load_ios_brand_timeline(
    idx: &IosBackupIndex,
    tmp_dir: &Path,
    source_batch: &str,
    out: &mut Vec<IngestRecord>,
) -> Result<usize> {
    let Some(btdb) = &idx.brand_timeline_db else {
        return Ok(0);
    };
    let conn = open_ios_sqlite(btdb, tmp_dir)?;
    let empty_captions = HashMap::new();
    let mut count = 0usize;

    for (table, tag) in [
        ("BrandTimeline", "brand_tl"),
        ("BrandTimelineNotification", "brand_tl_notif"),
    ] {
        if !table_exists(&conn, table)? {
            continue;
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT userName, createTime, msgLocalId, msgServerId, type, message
             FROM \"{table}\"
             WHERE userName IS NOT NULL AND message IS NOT NULL
             ORDER BY createTime ASC, msgLocalId ASC"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let room_id: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            if room_id.is_empty() {
                continue;
            }
            let create_time: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(0);
            let local_id: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
            let server_id: i64 = r.get::<_, Option<i64>>(3)?.unwrap_or(0);
            let msg_type: i64 = r.get::<_, Option<i64>>(4)?.unwrap_or(49);
            let body_raw: String = match r.get_ref(5)? {
                rusqlite::types::ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
                rusqlite::types::ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                _ => continue,
            };
            if body_raw.is_empty() {
                continue;
            }

            let sub_type = if msg_type == 49 {
                extract_appmsg_type(&body_raw).unwrap_or(0)
            } else {
                0
            };
            let source_key = format!("{source_batch}:{tag}:{room_id}:{local_id}");
            let msg_key = if server_id > 0 {
                format!("srv:{room_id}:{server_id}")
            } else {
                format!("loc:{source_key}")
            };
            let sort_seq = create_time
                .saturating_mul(1000)
                .saturating_add(local_id.rem_euclid(1000));

            if msg_type == 49 {
                for item in extract_push_articles(&body_raw) {
                    out.push(IngestRecord::Article(ArticleInput {
                        canonical_key: item.canonical_key,
                        publisher_id: room_id.clone(),
                        publisher_name: None,
                        title: item.title,
                        author: item.author,
                        published_ts: item.pub_time.or(Some(create_time)),
                        canonical_url: item.fetch_url,
                        capture_state: "pending".into(),
                        html_sha256: None,
                        body_text: String::new(),
                        assets: BTreeMap::new(),
                        force: false,
                        ref_msg_key: Some(msg_key.clone()),
                        ref_item_index: item.item_index,
                    }));
                }
            }

            let parsed = rich::parse_rich_message(msg_type, sub_type, &body_raw, &empty_captions);
            let clean_text = parsed.readable_text.unwrap_or_else(|| body_raw.clone());

            let raw_json = serde_json::json!({
                "source": "ios_brand_timeline",
                "table": table,
                "local_id": local_id,
                "server_id": server_id,
                "msg_type": msg_type,
                "sub_type": sub_type,
                "content": body_raw,
            })
            .to_string();

            out.push(IngestRecord::Message(MessageInput {
                msg_key,
                source_key: Some(source_key),
                room_id: room_id.clone(),
                sender: room_id,
                server_id: (server_id > 0).then_some(server_id),
                msg_type,
                sub_type,
                sent_ts: create_time,
                sort_seq,
                outgoing: false,
                recalled: false,
                text: clean_text,
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json,
                attachments: Vec::new(),
            }));
            count += 1;
        }
    }
    Ok(count)
}

fn load_ios_transfers_from_mm(
    idx: &IosBackupIndex,
    tmp_dir: &Path,
    self_wxid: &str,
    out: &mut Vec<IngestRecord>,
) -> Result<usize> {
    let Some(mmdb) = &idx.mm_db else {
        return Ok(0);
    };
    let mm_conn = open_ios_sqlite(mmdb, tmp_dir)?;

    let mut st = mm_conn.prepare(
        "SELECT name FROM sqlite_master
         WHERE type='table' AND (name = 'MessageBizExtTable' OR name LIKE 'MessageNewBizExtTable_%')
         ORDER BY name",
    )?;
    let tables: Vec<String> = st
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if tables.is_empty() {
        return Ok(0);
    }

    struct RawBizExt {
        table: String,
        biz_id: String,
        chat: String,
        room_md5: String,
        local_id: i64,
        inner_type: i64,
        ios_status: Option<i64>,
    }

    let mut raw_rows: Vec<RawBizExt> = Vec::new();
    let mut needed_rooms: HashMap<String, BTreeSet<i64>> = HashMap::new();

    for tbl in tables {
        let has_status = column_exists(&mm_conn, &tbl, "status")?;
        let st_col = if has_status { "status" } else { "NULL" };
        let mut q = mm_conn.prepare(&format!(
            "SELECT bizId, chatUsername, msgLocalId, msgInnerType, {st_col}
             FROM \"{tbl}\"
             WHERE bizId IS NOT NULL AND chatUsername IS NOT NULL"
        ))?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let biz_id: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            let chat: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            let local_id: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
            let inner_type: i64 = r.get::<_, Option<i64>>(3)?.unwrap_or(0);
            let ios_status: Option<i64> = r.get(4).ok().flatten();
            if biz_id.is_empty() || chat.is_empty() || !matches!(inner_type, 2000 | 2001) {
                continue;
            }
            let room_md5 = md5_hex(&chat);
            if local_id > 0 {
                needed_rooms
                    .entry(room_md5.clone())
                    .or_default()
                    .insert(local_id);
            }
            raw_rows.push(RawBizExt {
                table: tbl.clone(),
                biz_id,
                chat,
                room_md5,
                local_id,
                inner_type,
                ios_status,
            });
        }
    }

    if raw_rows.is_empty() {
        return Ok(0);
    }

    // Resolve `(MesSvrID, CreateTime, Des, Message)` by primary-key lookup on `DB/message_*.sqlite`.
    struct IosTransferMsgMeta {
        svr: i64,
        ts: i64,
        des: i64,
        message: Option<String>,
    }
    let mut msg_lookup: HashMap<(String, i64), IosTransferMsgMeta> = HashMap::new();
    for mdb in &idx.message_dbs {
        if mdb.is_biz || mdb.name == "DB/MM.sqlite" {
            continue;
        }
        let conn = open_ios_sqlite(mdb, tmp_dir)?;
        let chat_tables = list_ios_chat_tables(&conn)?;
        for tname in chat_tables {
            let rmd5 = tname
                .strip_prefix("Chat_")
                .unwrap_or(&tname)
                .to_ascii_lowercase();
            let Some(lids) = needed_rooms.get(&rmd5) else {
                continue;
            };
            let has_message = column_exists(&conn, &tname, "Message")?;
            let msg_col = if has_message { "Message" } else { "NULL" };
            let mut q = conn.prepare(&format!(
                "SELECT MesSvrID, CreateTime, Des, {msg_col} FROM \"{tname}\" WHERE MesLocalID = ?1"
            ))?;
            for &lid in lids {
                if let Ok(meta) = q.query_row([lid], |r| {
                    Ok(IosTransferMsgMeta {
                        svr: r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                        ts: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                        des: r.get::<_, Option<i64>>(2)?.unwrap_or(1),
                        message: r.get::<_, Option<String>>(3).ok().flatten(),
                    })
                }) {
                    msg_lookup.insert((rmd5.clone(), lid), meta);
                }
            }
        }
    }

    let mut count = 0usize;
    for row in raw_rows {
        let meta = msg_lookup.get(&(row.room_md5, row.local_id));
        let server_id = meta.and_then(|m| (m.svr > 0).then_some(m.svr));
        let begin_ts = meta.and_then(|m| (m.ts > 0).then_some(m.ts));
        let is_group = row.chat.ends_with("@chatroom") || row.chat.ends_with("@im.chatroom");
        let parsed_xml = if row.inner_type == 2000 {
            meta.and_then(|m| m.message.as_deref())
                .map(crate::wechat::rich::extract_transfer_details)
        } else {
            None
        };
        let xml_sender_prefix = if is_group {
            meta.and_then(|m| m.message.as_deref()).and_then(|msg| {
                let (prefix, rest) = msg.split_once(":\n")?;
                let p = prefix.trim();
                (!p.is_empty() && !p.contains('<') && rest.contains('<')).then(|| p.to_string())
            })
        } else {
            None
        };
        let (fallback_payer, fallback_receiver) = match meta.map(|m| m.des) {
            Some(0) => (
                (!self_wxid.is_empty()).then(|| self_wxid.to_string()),
                (!is_group).then(|| row.chat.clone()),
            ),
            Some(_) => (
                if is_group {
                    xml_sender_prefix
                } else {
                    Some(row.chat.clone())
                },
                (!is_group && !self_wxid.is_empty()).then(|| self_wxid.to_string()),
            ),
            None => (None, None),
        };
        let payer = parsed_xml
            .as_ref()
            .and_then(|p| p.payer.clone())
            .or(fallback_payer);
        let receiver = parsed_xml
            .as_ref()
            .and_then(|p| p.receiver.clone())
            .or(fallback_receiver);

        let (transfer_id, kind, status_code) = if row.inner_type == 2000 {
            // Verified against macOS WeChat `transfer` status_code: iOS status=1 maps to 3 (received),
            // status=0 maps to 1 (pending). Prefer terminal XML `<paysubtype>` (e.g. 4/9 refunded,
            // 5/10 expired) over binary `ios_status=1` so refunded/expired transfers are not labeled received.
            let xml_status = parsed_xml
                .as_ref()
                .and_then(|p| crate::wechat::rich::transfer_status_code_from_subtype(p.pay_subtype.as_deref()));
            let mapped = match xml_status {
                Some(4 | 5) => xml_status,
                _ => match row.ios_status {
                    Some(1) => Some(3),
                    Some(0) => Some(1),
                    _ => xml_status,
                },
            };
            (row.biz_id, "transfer".to_string(), mapped)
        } else {
            // For red_envelope, iOS only records presence or binary 0/1; emit None so richer
            // macOS status_code (1..4) is never overwritten via COALESCE.
            (format!("hb:{}", row.biz_id), "red_envelope".to_string(), None)
        };

        let raw_json = serde_json::json!({
            "source": "ios_backup",
            "table": row.table,
            "local_id": row.local_id,
            "ios_status": row.ios_status,
        })
        .to_string();

        out.push(IngestRecord::Transfer(TransferInput {
            transfer_id,
            kind,
            room_id: Some(row.chat),
            payer,
            receiver,
            server_id,
            status_code,
            begin_ts,
            modified_ts: None,
            raw_json: Some(raw_json),
        }));
        count += 1;
    }

    Ok(count)
}

fn load_ios_friend_requests(
    idx: &IosBackupIndex,
    tmp_dir: &Path,
    out: &mut Vec<IngestRecord>,
) -> Result<usize> {
    let mut count = 0usize;
    for mdb in &idx.message_dbs {
        if mdb.is_biz || mdb.name == "DB/MM.sqlite" {
            continue;
        }
        let conn = open_ios_sqlite(mdb, tmp_dir)?;
        let mut st = conn.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Hello_%' ORDER BY name",
        )?;
        let tables: Vec<String> = st
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for tbl in tables {
            let has_opcode = column_exists(&conn, &tbl, "OpCode")?;
            let op_col = if has_opcode { "OpCode" } else { "NULL" };
            let mut q = conn.prepare(&format!(
                "SELECT CreateTime, Des, Type, {op_col}, UsrName, Message
                 FROM \"{tbl}\"
                 ORDER BY CreateTime ASC, MesLocalID ASC"
            ))?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let ts: i64 = r.get::<_, Option<i64>>(0)?.unwrap_or(0);
                let des: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(1);
                let msg_type: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(37);
                let opcode: Option<i64> = r.get(3).ok().flatten();
                let usr_col: String = r.get::<_, Option<String>>(4)?.unwrap_or_default();
                let xml: String = match r.get_ref(5)? {
                    rusqlite::types::ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
                    rusqlite::types::ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                    _ => String::new(),
                };

                let xml_from = extract_loose_xml_attr(&xml, "fromusername");
                let username = match xml_from.as_deref() {
                    Some(u) if !u.is_empty() && !u.ends_with("@stranger") => u.to_string(),
                    _ if !usr_col.is_empty() => usr_col,
                    Some(u) if !u.is_empty() => u.to_string(),
                    _ => continue,
                };
                let content = extract_loose_xml_attr(&xml, "content").filter(|s| !s.is_empty());
                let remark = extract_loose_xml_attr(&xml, "fromnickname").filter(|s| !s.is_empty());
                let scene =
                    extract_loose_xml_attr(&xml, "scene").and_then(|s| s.parse::<i64>().ok());
                let req_type = opcode
                    .filter(|&v| v > 0)
                    .or_else(|| {
                        extract_loose_xml_attr(&xml, "opcode").and_then(|s| s.parse::<i64>().ok())
                    })
                    .or(Some(msg_type));

                out.push(IngestRecord::FriendRequest(FriendRequestInput {
                    username,
                    req_type,
                    ts,
                    content,
                    is_sender: des == 0,
                    scene,
                    remark,
                    labels_json: None,
                }));
                count += 1;
            }
        }
    }
    Ok(count)
}

#[allow(clippy::too_many_arguments)]
fn backfill_ios_live_photos(
    idx: &IosBackupIndex,
    tmp_dir: &Path,
    self_wxid: &str,
    state: &IosImportState,
    md5_to_handle: &HashMap<String, String>,
    dict_pool: &ZstdDictPool,
    sink: &mut dyn BlobSink,
    out: &mut Vec<IngestRecord>,
) -> Result<usize> {
    // Only backfill Live Photos for tables already completed in an earlier sync; uncompleted tables
    // will emit `main_live_video` directly during `extract_ios_chat_table`.
    let mut by_room: HashMap<String, Vec<i64>> = HashMap::new();
    for ((rmd5, lid), img) in &idx.images {
        if img.live_video.is_some() {
            by_room.entry(rmd5.clone()).or_default().push(*lid);
        }
    }
    if by_room.is_empty() {
        return Ok(0);
    }

    let mut count = 0usize;
    for mdb in &idx.message_dbs {
        if mdb.is_biz || mdb.name == "DB/MM.sqlite" {
            continue;
        }
        let conn = open_ios_sqlite(mdb, tmp_dir)?;
        for tname in list_ios_chat_tables(&conn)? {
            let table_key = format!("{}:{tname}", mdb.name);
            if !state.completed_tables.contains(&table_key) {
                continue;
            }
            let room_md5 = tname
                .strip_prefix("Chat_")
                .unwrap_or(&tname)
                .to_ascii_lowercase();
            let Some(lids) = by_room.get(&room_md5) else {
                continue;
            };
            let room_id = md5_to_handle
                .get(&room_md5)
                .cloned()
                .unwrap_or_else(|| format!("unknown:{room_md5}"));
            let is_group = room_id.ends_with("@chatroom") || room_id.ends_with("@im.chatroom");
            let has_ct = column_exists(&conn, &tname, "WCDB_CT_Message")?;
            let ct_col = if has_ct { "WCDB_CT_Message" } else { "0" };
            let mut q = conn.prepare(&format!(
                "SELECT CreateTime, Des, MesLocalID, Message, MesSvrID, Type, {ct_col}
                 FROM \"{tname}\" WHERE MesLocalID = ?1"
            ))?;

            for &lid in lids {
                let Ok(row_opt) = q.query_row([lid], |r| {
                    let create_time: i64 = r.get::<_, Option<i64>>(0)?.unwrap_or(0);
                    let des: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(1);
                    let local_id: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
                    let server_id: i64 = r.get::<_, Option<i64>>(4)?.unwrap_or(0);
                    let msg_type: i64 = r.get::<_, Option<i64>>(5)?.unwrap_or(0);
                    let wcdb_ct: i64 = r.get::<_, Option<i64>>(6)?.unwrap_or(0);
                    let content_raw = match r.get_ref(3)? {
                        rusqlite::types::ValueRef::Text(b) => {
                            String::from_utf8_lossy(b).into_owned()
                        }
                        rusqlite::types::ValueRef::Blob(b) => {
                            if (wcdb_ct != 0 || b.starts_with(&ZSTD_FRAME_MAGIC))
                                && b.starts_with(&ZSTD_FRAME_MAGIC)
                            {
                                dict_pool
                                    .decompress(b)
                                    .map(|dec| String::from_utf8_lossy(&dec).into_owned())
                                    .unwrap_or_default()
                            } else {
                                String::from_utf8_lossy(b).into_owned()
                            }
                        }
                        _ => String::new(),
                    };
                    Ok((create_time, des, local_id, content_raw, server_id, msg_type))
                }) else {
                    continue;
                };
                let (create_time, des, local_id, content_raw, server_id, msg_type) = row_opt;
                if msg_type != 3 {
                    continue;
                }
                let Some(img) = idx.images.get(&(room_md5.clone(), local_id)) else {
                    continue;
                };
                let Some(lv_att) = stage_ios_live_video(img, sink) else {
                    continue;
                };
                let mut attachments = Vec::new();
                if let Some(img_att) = stage_ios_image(img, sink) {
                    attachments.push(img_att);
                }
                attachments.push(lv_att);

                let outgoing = des == 0;
                let (sender, body_raw) = if outgoing {
                    (self_wxid.to_string(), content_raw)
                } else if is_group {
                    if let Some((s, rest)) = content_raw.split_once(":\n") {
                        if !s.is_empty() && !s.contains('<') && s.len() < 128 {
                            (s.to_string(), rest.to_string())
                        } else {
                            (room_id.clone(), content_raw)
                        }
                    } else {
                        (room_id.clone(), content_raw)
                    }
                } else {
                    (room_id.clone(), content_raw)
                };

                let source_key = format!("{}:{room_id}:{local_id}", state.source_batch);
                let msg_key = if server_id > 0 {
                    format!("srv:{room_id}:{server_id}")
                } else {
                    format!("loc:{source_key}")
                };
                let sort_seq = create_time
                    .saturating_mul(1000)
                    .saturating_add(local_id.rem_euclid(1000));
                let raw_json = serde_json::json!({
                    "source": "ios_backup",
                    "local_id": local_id,
                    "server_id": server_id,
                    "msg_type": msg_type,
                    "sub_type": 0,
                    "content": body_raw,
                })
                .to_string();

                out.push(IngestRecord::Message(MessageInput {
                    msg_key,
                    source_key: Some(source_key),
                    room_id: room_id.clone(),
                    sender,
                    server_id: (server_id > 0).then_some(server_id),
                    msg_type,
                    sub_type: 0,
                    sent_ts: create_time,
                    sort_seq,
                    outgoing,
                    recalled: false,
                    text: String::new(),
                    reply_to_key: None,
                    forwarded_json: None,
                    recall_target_server_id: None,
                    raw_json,
                    attachments,
                }));
                count += 1;
            }
        }
    }
    Ok(count)
}

/// Forgiving XML attribute extractor that tolerates unquoted sibling attributes
/// such as `hadmmcontactdelete=1` in iOS WeChat `Hello_*` payloads.
fn extract_loose_xml_attr(xml: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let mut offset = 0usize;
    while let Some(pos) = xml[offset..].find(&needle) {
        let abs = offset + pos;
        let boundary_ok = abs == 0
            || matches!(
                xml.as_bytes()[abs - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'<'
            );
        let val_start = abs + needle.len();
        if boundary_ok {
            if let Some(end_rel) = xml[val_start..].find('"') {
                let raw = &xml[val_start..val_start + end_rel];
                let unescaped = raw
                    .replace("&quot;", "\"")
                    .replace("&apos;", "'")
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&amp;", "&");
                return Some(unescaped);
            }
            return None;
        }
        offset = val_start;
    }
    None
}

fn stage_ios_image(img: &IosImagePaths, sink: &mut dyn BlobSink) -> Option<AttachmentInput> {
    let orig_path = img
        .hd
        .as_ref()
        .or(img.regular.as_ref())
        .or(img.mid.as_ref());

    let thumb_sha = img.thumb.as_ref().and_then(|tp| {
        let raw = fs::read(tp).ok()?;
        let (decoded, _mime) = decode_dat(&raw, None, None).ok()?;
        sink.stage_bytes(&decoded).ok().map(|(s, _)| s)
    });

    if let Some(op) = orig_path {
        if let Ok(raw) = fs::read(op) {
            if let Ok((decoded, mime)) = decode_dat(&raw, None, None) {
                if let Ok((sha, len)) = sink.stage_bytes(&decoded) {
                    return Some(AttachmentInput {
                        slot: "main".into(),
                        role: "image".into(),
                        quality: "original".into(),
                        blob_sha256: Some(sha),
                        thumb_sha256: thumb_sha,
                        bytes: Some(len),
                        mime: Some(mime.to_string()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    });
                }
            }
        }
    }

    if let Some(tp) = &img.thumb {
        if let Ok(raw) = fs::read(tp) {
            if let Ok((decoded, mime)) = decode_dat(&raw, None, None) {
                if let Ok((sha, len)) = sink.stage_bytes(&decoded) {
                    return Some(AttachmentInput {
                        slot: "main".into(),
                        role: "image".into(),
                        quality: "thumb".into(),
                        blob_sha256: Some(sha.clone()),
                        thumb_sha256: Some(sha),
                        bytes: Some(len),
                        mime: Some(mime.to_string()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    });
                }
            }
        }
    }
    None
}

fn stage_ios_video(vid: &IosVideoPaths, sink: &mut dyn BlobSink) -> Option<AttachmentInput> {
    let thumb_sha = vid.thumb.as_ref().and_then(|tp| {
        let raw = fs::read(tp).ok()?;
        let (decoded, _mime) = decode_dat(&raw, None, None).ok()?;
        sink.stage_bytes(&decoded).ok().map(|(s, _)| s)
    });

    if let Some(mp4) = &vid.mp4 {
        if let Ok((sha, len)) = sink.stage_file_streaming(mp4) {
            if len > 0 {
                return Some(AttachmentInput {
                    slot: "main".into(),
                    role: "video".into(),
                    quality: "original".into(),
                    blob_sha256: Some(sha),
                    thumb_sha256: thumb_sha,
                    bytes: Some(len),
                    mime: Some("video/mp4".into()),
                    filename: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                });
            }
        }
    }

    if let Some(t_sha) = thumb_sha {
        let t_len = vid
            .thumb
            .as_ref()
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| m.len());
        return Some(AttachmentInput {
            slot: "main".into(),
            role: "video".into(),
            quality: "thumb".into(),
            blob_sha256: Some(t_sha.clone()),
            thumb_sha256: Some(t_sha),
            bytes: t_len,
            mime: Some("image/jpeg".into()),
            filename: None,
            duration_ms: None,
            width: None,
            height: None,
        });
    }
    None
}

// ---------------------------------------------------------------------------
// Minimal XML & protobuf helpers
// ---------------------------------------------------------------------------

fn extract_appmsg_type(xml: &str) -> Option<i64> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut depth = 0usize;
    let mut appmsg_depth: Option<usize> = None;
    let mut in_type = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                if e.name().as_ref().eq_ignore_ascii_case(b"appmsg") && appmsg_depth.is_none() {
                    appmsg_depth = Some(depth);
                } else if appmsg_depth == Some(depth - 1)
                    && e.name().as_ref().eq_ignore_ascii_case(b"type")
                {
                    in_type = true;
                }
            }
            Ok(Event::Text(t)) if in_type => {
                if let Ok(v) = t.unescape() {
                    if let Ok(n) = v.trim().parse::<i64>() {
                        return Some(n);
                    }
                }
            }
            Ok(Event::End(e)) => {
                if e.name().as_ref().eq_ignore_ascii_case(b"type") {
                    in_type = false;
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

fn extract_appmsg_title(xml: &str) -> Option<String> {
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

fn extract_recall_newmsgid(xml: &str) -> Option<i64> {
    if !xml.contains("revokemsg") {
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

enum ProtoVal<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn proto_fields(mut buf: &[u8]) -> Vec<(u32, ProtoVal<'_>)> {
    let mut out = Vec::new();
    while !buf.is_empty() {
        let Some((key, rest)) = read_varint(buf) else {
            break;
        };
        buf = rest;
        let tag = (key >> 3) as u32;
        let wire = key & 7;
        match wire {
            0 => {
                let Some((v, r)) = read_varint(buf) else {
                    break;
                };
                out.push((tag, ProtoVal::Varint(v)));
                buf = r;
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
                out.push((tag, ProtoVal::Bytes(&r[..len])));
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

fn read_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for (i, &b) in buf.iter().enumerate() {
        if shift >= 64 {
            return None;
        }
        val |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Some((val, &buf[i + 1..]));
        }
        shift += 7;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn encode_bytes_field(tag: u32, data: &[u8], out: &mut Vec<u8>) {
        encode_varint(((tag as u64) << 3) | 2, out);
        encode_varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    fn add_backup_file(manifest: &Connection, backup_dir: &Path, rel_path: &str, bytes: &[u8]) {
        let fid = hex::encode(Sha256::digest(rel_path.as_bytes()))[..40].to_string();
        let shard = backup_dir.join(&fid[..2]);
        fs::create_dir_all(&shard).unwrap();
        fs::write(shard.join(&fid), bytes).unwrap();
        manifest
            .execute(
                "INSERT INTO Files(fileID, domain, relativePath, flags) VALUES(?1, ?2, ?3, 1)",
                rusqlite::params![fid, WECHAT_IOS_DOMAIN, rel_path],
            )
            .unwrap();
    }

    #[test]
    fn ios_doctor_and_standalone_import_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let backup_dir = tmp.path().join("backup");
        fs::create_dir_all(&backup_dir).unwrap();

        let self_wxid = "wxid_self_owner";
        let peer_wxid = "wxid_alice";
        let room_wxid = "10001@chatroom";
        let acct_md5 = md5_hex(self_wxid);
        let peer_md5 = md5_hex(peer_wxid);
        let room_md5 = md5_hex(room_wxid);

        // Build synthetic WCDB_Contact.sqlite with tags and OpenIMContact
        let contact_src = tmp.path().join("WCDB_Contact.sqlite");
        {
            let c = Connection::open(&contact_src).unwrap();
            c.execute(
                "CREATE TABLE Friend (userName TEXT, dbContactRemark BLOB, dbContactChatRoom BLOB, dbContactProfile BLOB)",
                [],
            )
            .unwrap();
            c.execute(
                "CREATE TABLE ContactTagTable (uiID INTEGER, nsName TEXT)",
                [],
            )
            .unwrap();
            c.execute(
                "CREATE TABLE ContactTagRelationTable (uiID INTEGER, userName TEXT)",
                [],
            )
            .unwrap();
            c.execute("INSERT INTO ContactTagTable VALUES (1, 'Friends')", [])
                .unwrap();
            c.execute(
                "INSERT INTO ContactTagRelationTable VALUES (1, ?1)",
                [peer_wxid],
            )
            .unwrap();

            let mut alice_remark = Vec::new();
            encode_bytes_field(1, b"Alice", &mut alice_remark);
            encode_bytes_field(2, b"alice_id", &mut alice_remark);
            encode_bytes_field(3, b"Alice Remark", &mut alice_remark);
            let mut alice_prof = Vec::new();
            encode_bytes_field(2, b"CN", &mut alice_prof);
            encode_bytes_field(3, b"Shanghai", &mut alice_prof);
            encode_bytes_field(5, b"Hello world", &mut alice_prof);
            c.execute(
                "INSERT INTO Friend VALUES (?1, ?2, NULL, ?3)",
                rusqlite::params![peer_wxid, alice_remark, alice_prof],
            )
            .unwrap();

            let mut room_remark = Vec::new();
            encode_bytes_field(1, b"Dev Group", &mut room_remark);
            let mut room_blob = Vec::new();
            encode_bytes_field(
                1,
                format!("{self_wxid};{peer_wxid}").as_bytes(),
                &mut room_blob,
            );
            encode_bytes_field(2, self_wxid.as_bytes(), &mut room_blob);
            encode_bytes_field(
                6,
                format!(
                    "<RoomData><Member UserName=\"{peer_wxid}\"><DisplayName>Ali</DisplayName></Member></RoomData>"
                )
                .as_bytes(),
                &mut room_blob,
            );
            c.execute(
                "INSERT INTO Friend VALUES (?1, ?2, ?3, NULL)",
                rusqlite::params![room_wxid, room_remark, room_blob],
            )
            .unwrap();
        }

        // Build synthetic message_1.sqlite including plain Zstd row
        let msg_src = tmp.path().join("message_1.sqlite");
        {
            let c = Connection::open(&msg_src).unwrap();
            c.execute(
                &format!(
                    "CREATE TABLE \"Chat_{peer_md5}\" (CreateTime INTEGER, Des INTEGER, MesLocalID INTEGER, Message BLOB, MesSvrID INTEGER, Type INTEGER, WCDB_CT_Message INTEGER)"
                ),
                [],
            )
            .unwrap();
            let zstd_hello = zstd::stream::encode_all(Cursor::new(b"hi from zstd ios"), 1).unwrap();
            c.execute(
                &format!(
                    "INSERT INTO \"Chat_{peer_md5}\" VALUES (1700000100, 1, 1, ?1, 90001, 1, 2)"
                ),
                [zstd_hello],
            )
            .unwrap();
            c.execute(
                &format!("INSERT INTO \"Chat_{peer_md5}\" VALUES (1700000200, 0, 2, '<msg><img/></msg>', 90002, 3, 0)"),
                [],
            )
            .unwrap();
            c.execute(
                &format!("INSERT INTO \"Chat_{peer_md5}\" VALUES (1700000300, 1, 3, '<msg><voicemsg/></msg>', 90003, 34, 0)"),
                [],
            )
            .unwrap();
            c.execute(
                &format!("INSERT INTO \"Chat_{peer_md5}\" VALUES (1700000400, 0, 4, '<msg><videomsg/></msg>', 90004, 43, 0)"),
                [],
            )
            .unwrap();
            c.execute(
                &format!(
                    "CREATE TABLE \"Chat_{room_md5}\" (CreateTime INTEGER, Des INTEGER, MesLocalID INTEGER, Message TEXT, MesSvrID INTEGER, Type INTEGER, WCDB_CT_Message INTEGER)"
                ),
                [],
            )
            .unwrap();
            let quote_xml = format!(
                "{peer_wxid}:\n<msg><appmsg><title>reply text</title><type>57</type><refermsg><svrid>90001</svrid></refermsg></appmsg></msg>"
            );
            c.execute(
                &format!(
                    "INSERT INTO \"Chat_{room_md5}\" VALUES (1700000500, 1, 10, ?1, 90010, 49, 0)"
                ),
                [quote_xml],
            )
            .unwrap();
            c.execute(
                "CREATE TABLE \"Hello_test\" (CreateTime INTEGER, Des INTEGER, MesLocalID INTEGER, MesSvrID INTEGER, Type INTEGER, OpCode INTEGER, Status INTEGER, UsrName TEXT, Message TEXT)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO \"Hello_test\" VALUES (1700000600, 1, 1, 90011, 37, 2, 4, 'v3_abc@stranger', '<msg  hadmmcontactdelete=1 fromusername=\"wxid_newfriend\" fromnickname=\"Bob\" content=\"Hi &quot;team&quot;\" scene=\"14\" opcode=\"2\"/>')",
                [],
            )
            .unwrap();
        }

        // Build synthetic DB/MM.sqlite with MessageNewBizExtTable_0 + MessageBizExtTable
        let mm_src = tmp.path().join("MM.sqlite");
        {
            let c = Connection::open(&mm_src).unwrap();
            c.execute(
                "CREATE TABLE MessageNewBizExtTable_0 (bizId TEXT, chatUsername TEXT, msgLocalId INTEGER, msgType INTEGER, msgInnerType INTEGER, status INTEGER)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO MessageNewBizExtTable_0 VALUES ('10000500019999', ?1, 1, 49, 2000, 1)",
                [peer_wxid],
            )
            .unwrap();
            c.execute(
                "CREATE TABLE MessageBizExtTable (bizId TEXT, chatUsername TEXT, msgLocalId INTEGER, msgType INTEGER, msgInnerType INTEGER)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO MessageBizExtTable VALUES ('10000399018888', ?1, 10, 49, 2001)",
                [room_wxid],
            )
            .unwrap();
        }

        // Build synthetic brandTimelineMsg/message.db
        let bt_src = tmp.path().join("brand_timeline.db");
        {
            let c = Connection::open(&bt_src).unwrap();
            c.execute(
                "CREATE TABLE BrandTimeline (userName TEXT, createTime INTEGER, msgLocalId INTEGER, msgServerId INTEGER, type INTEGER, status INTEGER, message TEXT)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO BrandTimeline VALUES ('gh_demo_pub', 1700000700, 1, 90020, 49, 1, '<msg><appmsg><title>Demo Timeline Post</title><type>5</type><url>https://mp.weixin.qq.com/s?__biz=MzA=&amp;mid=100&amp;idx=1&amp;sn=abc</url></appmsg></msg>')",
                [],
            )
            .unwrap();
            c.execute(
                "CREATE TABLE BrandTimelineNotification (userName TEXT, createTime INTEGER, msgLocalId INTEGER, msgServerId INTEGER, type INTEGER, message TEXT)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO BrandTimelineNotification VALUES ('gh_demo_pub', 1700000710, 2, 90021, 1, 'Welcome subscriber')",
                [],
            )
            .unwrap();
        }

        let manifest = Connection::open(backup_dir.join("Manifest.db")).unwrap();
        manifest
            .execute(
                "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, flags INTEGER)",
                [],
            )
            .unwrap();
        add_backup_file(
            &manifest,
            &backup_dir,
            &format!("Documents/{acct_md5}/DB/WCDB_Contact.sqlite"),
            &fs::read(&contact_src).unwrap(),
        );
        add_backup_file(
            &manifest,
            &backup_dir,
            &format!("Documents/{acct_md5}/DB/message_1.sqlite"),
            &fs::read(&msg_src).unwrap(),
        );
        add_backup_file(
            &manifest,
            &backup_dir,
            &format!("Documents/{acct_md5}/DB/MM.sqlite"),
            &fs::read(&mm_src).unwrap(),
        );
        add_backup_file(
            &manifest,
            &backup_dir,
            &format!("Documents/{acct_md5}/brandTimelineMsg/message.db"),
            &fs::read(&bt_src).unwrap(),
        );
        let fake_jpg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0xFF, 0xD9];
        // Put HD image and Live Photo companion video in ImgV2/ to verify ImgV2 + Live Photo support.
        add_backup_file(
            &manifest,
            &backup_dir,
            &format!("Documents/{acct_md5}/ImgV2/{peer_md5}/2.pic_hd"),
            &fake_jpg,
        );
        add_backup_file(
            &manifest,
            &backup_dir,
            &format!("Documents/{acct_md5}/ImgV2/{peer_md5}/2.pic_hd.mp4"),
            b"\x00\x00\x00\x18ftypmp42fakelive",
        );
        // Ensure OpenData .pic_thum is NOT indexed as a chat file.
        add_backup_file(
            &manifest,
            &backup_dir,
            &format!("Documents/{acct_md5}/OpenData/{peer_md5}/2.pic_thum"),
            &fake_jpg,
        );
        add_backup_file(
            &manifest,
            &backup_dir,
            &format!("Documents/{acct_md5}/Audio/{peer_md5}/3.aud"),
            b"#!SILK_V3fakevoice",
        );
        add_backup_file(
            &manifest,
            &backup_dir,
            &format!("Documents/{acct_md5}/Video/{peer_md5}/4.mp4"),
            b"\x00\x00\x00\x18ftypmp42fakevideo",
        );
        add_backup_file(
            &manifest,
            &backup_dir,
            &format!("Documents/{acct_md5}/Video/{peer_md5}/4.video_thum"),
            &fake_jpg,
        );

        let doc = ios_doctor(&backup_dir, self_wxid, None).unwrap();
        assert!(doc.contact_db_found);
        assert!(doc.brand_timeline_db_found);
        assert_eq!(doc.message_dbs, vec!["DB/MM.sqlite", "DB/message_1.sqlite"]);
        assert_eq!(doc.chat_tables_found, 2);
        assert_eq!(doc.image_entries, 1);
        assert_eq!(doc.live_video_entries, 1);
        assert_eq!(doc.file_entries, 0);
        assert!(doc.errors.is_empty());

        let archive_root = tmp.path().join("archive");
        let mut db = ArchiveDb::init(&archive_root, "personal").unwrap();
        let state_path = tmp.path().join("ios-state.json");
        let rep = ios_collect_standalone(
            &backup_dir,
            self_wxid,
            &state_path,
            &mut db,
            None,
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(rep.tables_scanned, 2);
        assert_eq!(rep.messages_extracted, 5);
        assert_eq!(rep.brand_timeline_extracted, 2);
        assert_eq!(rep.transfers_extracted, 2);
        assert_eq!(rep.friend_requests_extracted, 1);
        assert_eq!(rep.live_videos_extracted, 1);
        assert_eq!(rep.zstd_decompressed, 1);
        assert_eq!(rep.zstd_failed, 0);
        assert_eq!(rep.blobs_staged, 4);

        // Verify Live Photo attachment sorts strictly after `main` image attachment.
        let imgs: Vec<(String, String)> = db
            .conn()
            .prepare(
                "SELECT ma.slot, ma.role
                 FROM message_attachments ma
                 JOIN messages m ON m.id = ma.message_id
                 WHERE m.msg_key = ?1
                 ORDER BY ma.slot",
            )
            .unwrap()
            .query_map([format!("srv:{peer_wxid}:90002")], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            imgs,
            vec![
                ("main".to_string(), "image".to_string()),
                ("main_live_video".to_string(), "live_video".to_string())
            ]
        );

        // Verify transfer status mapping (iOS status=1 -> status_code=3) & red_envelope hb: prefix.
        let transfers = db.list_transfers(10).unwrap();
        assert_eq!(transfers.len(), 2);
        let tr = transfers
            .iter()
            .find(|t| t.transfer_id == "10000500019999")
            .unwrap();
        assert_eq!(tr.status_code, Some(3));
        assert_eq!(tr.server_id, Some(90001));
        assert!(transfers
            .iter()
            .any(|t| t.transfer_id == "hb:10000399018888" && t.kind == "red_envelope"));

        // Verify Hello_* friend request XML parsing (with unquoted sibling attr + &quot; entity).
        let frs = db.list_friend_requests(10).unwrap();
        assert_eq!(frs.len(), 1);
        assert_eq!(frs[0].username, "wxid_newfriend");
        assert_eq!(frs[0].content.as_deref(), Some("Hi \"team\""));
        assert_eq!(frs[0].remark.as_deref(), Some("Bob"));
        assert_eq!(frs[0].scene, Some(14));
        assert!(!frs[0].is_sender);

        let rep2 = ios_collect_standalone(
            &backup_dir,
            self_wxid,
            &state_path,
            &mut db,
            None,
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(rep2.tables_scanned, 0);
        assert_eq!(rep2.tables_skipped, 2);
        assert_eq!(rep2.brand_timeline_extracted, 0);
        assert_eq!(rep2.transfers_extracted, 0);
        assert_eq!(rep2.friend_requests_extracted, 0);
        assert_eq!(rep2.live_videos_extracted, 0);
    }
}
