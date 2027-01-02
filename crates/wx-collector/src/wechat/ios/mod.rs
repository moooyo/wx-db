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
//! (`Emoticon.sqlite`), transfer/red-envelope status rows
//! (`MM.sqlite` `Message*BizExtTable*`), and friend requests (`Hello_*`).
mod aux;
mod manifest;
mod messages;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use wx_protocol::{now_ms, sha256_bytes, IngestRecord};
#[cfg(any(feature = "local-store", test))]
use wx_store::{
    db::{ArchiveDb, ArchivePaths},
    objects, search,
};

use crate::wechat::{
    dir_has_files, lock_spool,
    normalize::resolve_existing_file_within_root,
    spool::{
        ensure_private_dir, set_private_file_permissions, verify_private_file, HttpSyncTransport,
    },
};

use aux::{load_ios_contacts, load_ios_extras, load_ios_supplemental};
use manifest::{index_ios_backup, list_ios_chat_tables, open_ios_sqlite, ZstdDictPool};
use messages::extract_ios_chat_table;

#[cfg(any(feature = "local-store", test))]
const DEFAULT_MAX_RECORDS_PER_BATCH: usize = 20_000;
const STREAM_BUF_LEN: usize = 64 * 1024;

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
        set_private_file_permissions(tmp.as_file())?;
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
    let mut errors = Vec::new();
    let mut chat_tables_found = 0usize;

    if let Some(cdb) = &idx.contact_db {
        if let Err(e) = open_ios_sqlite(cdb) {
            errors.push(format!("{}: {e}", cdb.name));
        }
    } else {
        errors.push(format!(
            "contact DB (WCDB_Contact.sqlite) not found under Documents/{}/DB/",
            idx.account_md5
        ));
    }

    for mdb in &idx.message_dbs {
        match open_ios_sqlite(mdb).and_then(|c| list_ios_chat_tables(&c)) {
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
#[cfg(any(feature = "local-store", test))]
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

    let mut report = IosImportReport {
        backup_dir: backup_dir.display().to_string(),
        account_md5: idx.account_md5.clone(),
        loaded_zstd_dicts: dict_pool.loaded_ids.clone(),
        contacts_extracted: 0,
        moments_extracted: 0,
        emoticons_extracted: 0,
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

    let (contact_records, md5_to_handle) = load_ios_contacts(&idx)?;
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
        let (extra_records, moments_cnt, emoticons_cnt) = load_ios_extras(&idx)?;
        report.moments_extracted = moments_cnt;
        report.emoticons_extracted = emoticons_cnt;
        if !extra_records.is_empty() {
            db.ingest_batch(&extra_records)?;
            report.batches_delivered += 1;
        }
        state.extras_done = true;
        state.save(state_path)?;
    }

    let mut sink = StandaloneBlobSink {
        db_paths: db.paths().clone(),
        backup_root: idx.backup_root.clone(),
        blobs_staged: 0,
        bytes_staged: 0,
    };

    if !state.supplemental_done || force {
        let sup = load_ios_supplemental(
            &idx,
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
        let conn = open_ios_sqlite(mdb)?;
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
            if since_ts.is_none() {
                pending_tables.push(table_key);
            }

            if batch.len() >= DEFAULT_MAX_RECORDS_PER_BATCH {
                db.ingest_batch(&batch)?;
                batch.clear();
                if !pending_tables.is_empty() {
                    for tk in pending_tables.drain(..) {
                        state.completed_tables.insert(tk);
                    }
                    state.save(state_path)?;
                }
                report.batches_delivered += 1;
            }
        }
    }

    if !batch.is_empty() || !pending_tables.is_empty() {
        if !batch.is_empty() {
            db.ingest_batch(&batch)?;
            report.batches_delivered += 1;
        }
        if !pending_tables.is_empty() {
            for tk in pending_tables.drain(..) {
                state.completed_tables.insert(tk);
            }
            state.save(state_path)?;
        }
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
/// Stages blobs to `<spool>/staged/` and delivers over HTTPS/2 (`HttpSyncTransport`: missing-blob
/// dedup + streaming PUT / resumable chunked upload + `POST /api/sync/batch`) whenever staged
/// bytes reach `batch_mb` MiB or records reach `batch_records`, saving `<spool>/ios-state.json`
/// after every committed remote batch.
#[allow(clippy::too_many_arguments)]
pub fn ios_sync_to_remote(
    backup_dir: &Path,
    wxid: &str,
    spool_dir: &Path,
    server_url: &str,
    sync_token: &str,
    dict_dir: Option<&Path>,
    since_ts: Option<i64>,
    batch_mb: u64,
    batch_records: usize,
    no_index: bool,
    force: bool,
) -> Result<IosImportReport> {
    let transport = HttpSyncTransport::new(server_url, sync_token)?.with_no_index(no_index);
    let batch_byte_limit = batch_mb.max(32) * 1024 * 1024;
    let batch_record_limit = batch_records.max(1_000);
    let dict_pool = ZstdDictPool::load(dict_dir)?;

    ensure_private_dir(spool_dir)?;
    let collect_lock_path = spool_dir.join("collect.lock");
    if fs::symlink_metadata(&collect_lock_path).is_ok() {
        verify_private_file(&collect_lock_path)?;
    }
    let _lock = lock_spool(spool_dir)?;
    set_private_file_permissions(&_lock)?;
    let outbox_dir = spool_dir.join("outbox");
    let staged_dir = spool_dir.join("staged");
    let staged_slots = [spool_dir.join("staged-0"), spool_dir.join("staged-1")];
    ensure_private_dir(&outbox_dir)?;
    ensure_private_dir(&staged_dir)?;
    for s in &staged_slots {
        ensure_private_dir(s)?;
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
            transport.upload_staged_dir(leftover_stage)?;
        }
    }
    report.batches_delivered += deliver_spool_batches(&outbox_dir, &staged_dir, &transport)?;
    for s in &staged_slots {
        let _ = fs::remove_dir_all(s);
        let _ = ensure_private_dir(s);
    }

    let idx = index_ios_backup(backup_dir, wxid)?;
    report.account_md5 = idx.account_md5.clone();

    let (contact_records, md5_to_handle) = load_ios_contacts(&idx)?;
    if !state.contacts_done || force {
        if !contact_records.is_empty() {
            report.contacts_extracted = contact_records.len();
            write_outbox_batch(&outbox_dir, &contact_records)?;
            report.batches_delivered +=
                deliver_spool_batches(&outbox_dir, &staged_dir, &transport)?;
            eprintln!(
                "[ios-sync] synced {} contact/group records",
                contact_records.len()
            );
        }
        state.contacts_done = true;
        state.save(&state_path)?;
    }

    if !state.extras_done || force {
        let (extra_records, moments_cnt, emoticons_cnt) = load_ios_extras(&idx)?;
        report.moments_extracted = moments_cnt;
        report.emoticons_extracted = emoticons_cnt;
        if !extra_records.is_empty() {
            write_outbox_batch(&outbox_dir, &extra_records)?;
            report.batches_delivered +=
                deliver_spool_batches(&outbox_dir, &staged_dir, &transport)?;
            eprintln!(
                "[ios-sync] synced extras: {} moments, {} emoticons",
                moments_cnt, emoticons_cnt
            );
        }
        state.extras_done = true;
        state.save(&state_path)?;
    }

    let mut sup_blobs = 0usize;
    let mut sup_bytes = 0u64;
    if !state.supplemental_done || force {
        let mut sup_sink = SpoolBlobSink::new(&staged_dir, &idx.backup_root);
        let sup = load_ios_supplemental(
            &idx,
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
            report.batches_delivered +=
                deliver_spool_batches(&outbox_dir, &staged_dir, &transport)?;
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
        let conn = open_ios_sqlite(mdb)?;
        for table in list_ios_chat_tables(&conn)? {
            db_tables.push((db_idx, table));
        }
    }
    let total_tables = db_tables.len();

    // Double-buffered Mac -> Linux pipeline:
    // Producer extracts & stages into `staged-<slot>` while the delivery thread concurrently
    // uploads blobs and commits JSONL batches over HTTPS/2 on the other slot.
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
    let mut sink = SpoolBlobSink::new(&staged_slots[cur_slot], &idx.backup_root);
    let mut batch_records: Vec<IngestRecord> = Vec::new();
    let mut pending_tables: Vec<String> = Vec::new();
    let mut opened_db: Option<(usize, Connection)> = None;
    let mut seq_num = 0usize;

    let delivered_in_pipeline: usize = std::thread::scope(|scope| -> Result<usize> {
        let state_path_ref = &state_path;
        let staged_slots_ref = &staged_slots;
        let transport_ref = &transport;
        let mut consumer_state = state.clone();

        let consumer = scope.spawn(move || -> Result<usize> {
            let mut delivered = 0usize;
            while let Ok(job) = job_rx.recv() {
                if let Some(batch_path) = job.batch_path {
                    deliver_single_batch(
                        &batch_path,
                        &staged_slots_ref[job.slot],
                        transport_ref,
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
                    let conn = open_ios_sqlite(mdb)?;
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
                if since_ts.is_none() {
                    pending_tables.push(table_key);
                }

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
    ensure_private_dir(outbox_dir)?;
    let batch_path = outbox_dir.join(format!(
        "ios-batch-{:06}-{}-{}.jsonl",
        seq,
        now_ms(),
        std::process::id()
    ));
    let tmp = tempfile::NamedTempFile::new_in(outbox_dir)?;
    set_private_file_permissions(tmp.as_file())?;
    {
        let mut w = BufWriter::new(tmp.as_file());
        for rec in records {
            serde_json::to_writer(&mut w, rec)?;
            writeln!(w)?;
        }
        w.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(&batch_path)?;
    Ok(batch_path)
}

fn deliver_single_batch(
    batch_path: &Path,
    staged_dir: &Path,
    transport: &HttpSyncTransport,
) -> Result<()> {
    transport.upload_staged_dir(staged_dir)?;
    transport.deliver_jsonl_batch_file(batch_path)?;
    fs::remove_file(batch_path)?;
    if fs::symlink_metadata(staged_dir).is_ok_and(|m| m.file_type().is_dir()) {
        let _ = fs::remove_dir_all(staged_dir);
        let _ = ensure_private_dir(staged_dir);
    }
    Ok(())
}

fn deliver_spool_batches(
    outbox_dir: &Path,
    staged_dir: &Path,
    transport: &HttpSyncTransport,
) -> Result<usize> {
    ensure_private_dir(outbox_dir)?;
    let mut batches: Vec<PathBuf> = fs::read_dir(outbox_dir)?
        .filter_map(|e| {
            let entry = e.ok()?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let p = entry.path();
            if p.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                return None;
            }
            verify_private_file(&p).ok()?;
            Some(p)
        })
        .collect();
    batches.sort();
    if batches.is_empty() {
        return Ok(0);
    }

    transport.upload_staged_dir(staged_dir)?;

    let mut delivered = 0usize;
    let empty_stage = staged_dir.join(".empty-noop");
    for batch in &batches {
        deliver_single_batch(batch, &empty_stage, transport)?;
        delivered += 1;
    }

    if fs::symlink_metadata(staged_dir).is_ok_and(|m| m.file_type().is_dir()) {
        let _ = fs::remove_dir_all(staged_dir);
        let _ = ensure_private_dir(staged_dir);
    }
    Ok(delivered)
}

// ---------------------------------------------------------------------------
// Blob staging sinks (streaming, zero OOM for large videos/files)
// ---------------------------------------------------------------------------

pub(super) trait BlobSink {
    fn stage_bytes(&mut self, bytes: &[u8]) -> Result<(String, u64)>;
    fn stage_file_streaming(&mut self, src: &Path) -> Result<(String, u64)>;
    fn batch_bytes(&self) -> u64 {
        0
    }
    fn reset_batch(&mut self) {}
    fn switch_staged_dir(&mut self, _dir: &Path) {}
}

#[cfg(any(feature = "local-store", test))]
struct StandaloneBlobSink {
    db_paths: ArchivePaths,
    backup_root: PathBuf,
    blobs_staged: usize,
    bytes_staged: u64,
}

#[cfg(any(feature = "local-store", test))]
impl BlobSink for StandaloneBlobSink {
    fn stage_bytes(&mut self, bytes: &[u8]) -> Result<(String, u64)> {
        let sha = sha256_bytes(bytes);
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
        let safe_src = resolve_existing_file_within_root(&self.backup_root, src).with_context(
            || {
                format!(
                    "refusing to read iOS backup file outside backup root: {}",
                    src.display()
                )
            },
        )?;
        let (sha, len) = sha256_file_streaming(&safe_src)?;
        let dst = objects::object_path(&self.db_paths, &sha)?;
        if !dst.exists() {
            copy_atomic(&safe_src, &dst, &sha, false)?;
            self.blobs_staged += 1;
            self.bytes_staged += len;
        }
        Ok((sha, len))
    }
}

struct SpoolBlobSink {
    staged_dir: PathBuf,
    backup_root: PathBuf,
    seen_in_batch: BTreeSet<String>,
    batch_bytes: u64,
    total_blobs: usize,
    total_bytes: u64,
}

impl SpoolBlobSink {
    fn new(staged_dir: &Path, backup_root: &Path) -> Self {
        Self {
            staged_dir: staged_dir.to_path_buf(),
            backup_root: backup_root.to_path_buf(),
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
        let sha = sha256_bytes(bytes);
        let len = bytes.len() as u64;
        if self.seen_in_batch.insert(sha.clone())
            && crate::wechat::spool::stage_blob_atomic(&self.staged_dir, &sha, bytes)?
        {
            self.batch_bytes += len;
            self.total_blobs += 1;
            self.total_bytes += len;
        }
        Ok((sha, len))
    }

    fn stage_file_streaming(&mut self, src: &Path) -> Result<(String, u64)> {
        let safe_src = resolve_existing_file_within_root(&self.backup_root, src).with_context(
            || {
                format!(
                    "refusing to read iOS backup file outside backup root: {}",
                    src.display()
                )
            },
        )?;
        let (sha, len) = sha256_file_streaming(&safe_src)?;
        if self.seen_in_batch.insert(sha.clone()) {
            let dst = self.dst_path(&sha);
            match fs::symlink_metadata(&dst) {
                Ok(meta) => {
                    ensure!(
                        !meta.file_type().is_symlink() && meta.file_type().is_file(),
                        "refusing to use symlinked staged blob {}",
                        dst.display()
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    copy_atomic(&safe_src, &dst, &sha, true)?;
                    self.batch_bytes += len;
                    self.total_blobs += 1;
                    self.total_bytes += len;
                }
                Err(e) => return Err(e.into()),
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

fn copy_atomic(
    src: &Path,
    dst: &Path,
    expected_sha: &str,
    enforce_private_dir: bool,
) -> Result<()> {
    let src_meta = fs::symlink_metadata(src)?;
    ensure!(
        !src_meta.file_type().is_symlink() && src_meta.file_type().is_file(),
        "refusing to copy non-regular or symlinked source {}",
        src.display()
    );
    if let Some(parent) = dst.parent() {
        if enforce_private_dir {
            ensure_private_dir(parent)?;
        } else {
            fs::create_dir_all(parent)?;
        }
    }
    let parent = dst.parent().unwrap_or(Path::new("."));
    let tmp = tempfile::NamedTempFile::new_in(parent)?;
    set_private_file_permissions(tmp.as_file())?;
    {
        let mut r = BufReader::new(File::open(src)?);
        let mut w = BufWriter::new(tmp.as_file());
        let mut hasher = Sha256::new();
        let mut buf = [0u8; STREAM_BUF_LEN];
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            w.write_all(&buf[..n])?;
        }
        w.flush()?;
        let copied_sha = hex::encode(hasher.finalize());
        ensure!(
            copied_sha == expected_sha,
            "source file {} changed during copy (sha256 mismatch)",
            src.display()
        );
    }
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(dst) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error).with_context(|| format!("failed to persist {}", dst.display())),
    }
}
