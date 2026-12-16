//! macOS WeChat 4.2.1 collector: plain-file spool (`state.json` + transient `outbox/` + `staged/`),
//! read-only `doctor`, standalone `collect`, and `rsync` + `ssh wx-db ingest` two-step `sync`.
pub mod crypto;
pub mod emoticons;
pub mod extract;
pub mod ios;
pub mod keychain;
pub mod media;
pub mod realtime;
pub mod rich;
pub mod sns;
pub mod spool;
pub mod wal_btree;

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{bail, ensure, Context, Result};
use fs4::FileExt;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    db::{now_ms, ArchiveDb},
    objects, search,
};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardStamp {
    pub db_mtime: u64,
    #[serde(default)]
    pub db_mtime_ns: u32,
    pub db_size: u64,
    pub wal_mtime: u64,
    #[serde(default)]
    pub wal_mtime_ns: u32,
    pub wal_size: u64,
    #[serde(default)]
    pub wal_salt: Option<[u8; 8]>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCursor {
    pub last_sort_seq: i64,
    pub last_local_id: i64,
    #[serde(default)]
    pub max_local_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpgrade {
    pub msg_key: String,
    pub source_key: String,
    pub room_id: String,
    pub slot: String,
    pub role: String,
    pub media_md5: String,
    #[serde(default = "default_none_q")]
    pub current_quality: String,
    pub expires_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

fn default_none_q() -> String {
    "none".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectorState {
    pub source_batch: String,
    #[serde(default)]
    pub shard_stamps: BTreeMap<String, ShardStamp>,
    #[serde(default)]
    pub cursors: BTreeMap<String, TableCursor>,
    #[serde(default)]
    pub pending_upgrades: Vec<PendingUpgrade>,
}

impl Default for CollectorState {
    fn default() -> Self {
        Self {
            source_batch: format!("b{}", &Uuid::new_v4().to_string()[..8]),
            shard_stamps: BTreeMap::new(),
            cursors: BTreeMap::new(),
            pending_upgrades: Vec::new(),
        }
    }
}

impl CollectorState {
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
pub struct DoctorReport {
    pub wechat_dir: String,
    pub shards_found: usize,
    pub shards_decrypted: usize,
    pub v2_key_detected: bool,
    pub xor_tail_key: Option<u8>,
    pub errors: Vec<String>,
}

/// Read-only diagnostic checking key validity, shard decryption, and media key detection.
pub fn doctor(wechat_dir: &Path, wxid: &str, raw_key: &[u8; 32]) -> Result<DoctorReport> {
    let db_storage = wechat_dir.join("db_storage");
    ensure!(
        db_storage.is_dir(),
        "db_storage not found under {}",
        wechat_dir.display()
    );
    let mut shards = extract::find_matching_dbs(&db_storage.join("message"), "message_")?;
    shards.extend(extract::find_matching_dbs(
        &db_storage.join("message"),
        "biz_message_",
    )?);
    let contact = db_storage.join("contact/contact.db");
    if contact.exists() {
        shards.push(contact);
    }

    let mut cache = crypto::DerivedKeyCache::default();
    let mut decrypted = 0usize;
    let mut errors = Vec::new();
    for s in &shards {
        // Pure-in-memory WalDbReader verifies SQLCipher key, page-0 HMAC, SQLite header,
        // committed WAL frames, and sqlite_master B-tree with ZERO temp disk writes!
        match wal_btree::WalDbReader::open(s, raw_key, &mut cache, &[]) {
            Ok(reader) => {
                if reader.schemas().is_empty() {
                    errors.push(format!("{}: sqlite_master returned 0 tables", s.display()));
                } else {
                    decrypted += 1;
                }
            }
            Err(e) => errors.push(format!("{}: {e}", s.display())),
        }
    }

    Ok(DoctorReport {
        wechat_dir: wechat_dir.display().to_string(),
        shards_found: shards.len(),
        shards_decrypted: decrypted,
        v2_key_detected: media::discover_v2_aes_key(wechat_dir, wxid).is_some(),
        xor_tail_key: media::detect_xor_tail_key(&wechat_dir.join("msg/attach")),
        errors,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct CollectReport {
    pub records_extracted: usize,
    pub blobs_staged: usize,
    pub shards_scanned: usize,
    pub shards_skipped: usize,
    pub batch_file: Option<String>,
}

/// Collect into the plain-file Mac spool (`state.json` + `outbox/*.jsonl` + `staged/<xx>/<sha256>`).
pub fn collect_to_spool(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    spool_dir: &Path,
    since_ts: Option<i64>,
) -> Result<CollectReport> {
    fs::create_dir_all(spool_dir)?;
    let _lock = lock_spool(spool_dir)?;
    let state_path = spool_dir.join("state.json");
    let state_existed = state_path.exists();
    let mut state = CollectorState::load(&state_path)?;
    let prev_state = state.clone();

    let extracted = extract::extract_incremental(wechat_dir, wxid, raw_key, &mut state, since_ts)?;
    let outbox_dir = spool_dir.join("outbox");
    let staged_dir = spool_dir.join("staged");
    fs::create_dir_all(&outbox_dir)?;
    fs::create_dir_all(&staged_dir)?;

    let mut blobs_staged = 0usize;
    for (sha, bytes) in &extracted.staged_blobs {
        let shard = staged_dir.join(&sha[..2]);
        fs::create_dir_all(&shard)?;
        let dst = shard.join(sha);
        if !dst.exists() {
            let mut tmp = tempfile::NamedTempFile::new_in(&shard)?;
            tmp.write_all(bytes)?;
            tmp.as_file().sync_all()?;
            match tmp.persist_noclobber(&dst) {
                Ok(_) => {}
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(e.error)
                        .with_context(|| format!("failed to stage blob {}", dst.display()));
                }
            }
            blobs_staged += 1;
        }
    }

    let batch_file = if !extracted.records.is_empty() {
        let batch_path =
            outbox_dir.join(format!("batch-{}-{}.jsonl", now_ms(), std::process::id()));
        let mut tmp = tempfile::NamedTempFile::new_in(&outbox_dir)?;
        {
            let mut writer = std::io::BufWriter::new(&mut tmp);
            for rec in &extracted.records {
                serde_json::to_writer(&mut writer, rec)?;
                writeln!(writer)?;
            }
            writer.flush()?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(&batch_path)?;
        Some(batch_path.display().to_string())
    } else {
        None
    };

    if !state_existed || state != prev_state {
        state.save(&state_path)?;
    }
    Ok(CollectReport {
        records_extracted: extracted.records.len(),
        blobs_staged,
        shards_scanned: extracted.shards_scanned,
        shards_skipped: extracted.shards_skipped,
        batch_file,
    })
}

/// Standalone single-Mac collect: extract directly into local `archive.db` + `objects/`.
pub fn collect_standalone(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    state_path: &Path,
    db: &mut ArchiveDb,
    since_ts: Option<i64>,
) -> Result<CollectReport> {
    let state_existed = state_path.exists();
    let mut state = CollectorState::load(state_path)?;
    let prev_state = state.clone();
    let extracted = extract::extract_incremental(wechat_dir, wxid, raw_key, &mut state, since_ts)?;
    for bytes in extracted.staged_blobs.values() {
        let _ = objects::put_bytes(db.paths(), bytes)?;
    }
    let count = extracted.records.len();
    if count > 0 {
        db.ingest_batch(&extracted.records)?;
        search::sync_dirty(db)?;
    }
    if !state_existed || state != prev_state {
        state.save(state_path)?;
    }
    Ok(CollectReport {
        records_extracted: count,
        blobs_staged: extracted.staged_blobs.len(),
        shards_scanned: extracted.shards_scanned,
        shards_skipped: extracted.shards_skipped,
        batch_file: None,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncReport {
    pub collected: CollectReport,
    pub batches_delivered: usize,
}

/// Two-step Mac -> Linux sync: collect to spool, `rsync` blobs to `incoming/`, pipe each
/// `outbox/*.jsonl` batch to `ssh <host> <remote_bin> --root <remote_root> ingest`, and delete
/// transmitted local files on exit code `0`.
#[allow(clippy::too_many_arguments)]
pub fn sync_to_remote(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    spool_dir: &Path,
    ssh_host: &str,
    remote_root: &str,
    remote_bin: &str,
    since_ts: Option<i64>,
) -> Result<SyncReport> {
    let ssh_host = validate_ssh_host(ssh_host)?;
    let remote_root = validate_remote_path(remote_root, "remote_root")?;
    let remote_bin = validate_remote_path(remote_bin, "remote_bin")?;

    let collected = collect_to_spool(wechat_dir, wxid, raw_key, spool_dir, since_ts)?;
    let _lock = lock_spool(spool_dir)?;
    let outbox_dir = spool_dir.join("outbox");
    let staged_dir = spool_dir.join("staged");

    let mut batches: Vec<PathBuf> = fs::read_dir(&outbox_dir)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    batches.sort();

    if batches.is_empty() {
        return Ok(SyncReport {
            collected,
            batches_delivered: 0,
        });
    }

    // Step 1: rsync staged blobs using --size-only --partial-dir=.rsync-partial --compare-dest=../objects/.
    if staged_dir.is_dir() && dir_has_files(&staged_dir) {
        let src_arg = format!("{}/", staged_dir.display());
        let dst_arg = format!("{ssh_host}:{}/incoming/", remote_root.trim_end_matches('/'));
        let out = Command::new("rsync")
            .args([
                "-a",
                "--size-only",
                "--partial-dir=.rsync-partial",
                "--compare-dest=../objects/",
                "--",
            ])
            .arg(&src_arg)
            .arg(&dst_arg)
            .output()
            .context("failed to execute `rsync`")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let detail = stderr.trim();
            bail!(
                "rsync exited with {} ({}); keeping local spool untouched for next retry",
                out.status,
                detail.chars().take(400).collect::<String>()
            );
        }
    }

    // Step 2: pipe each outbox JSONL batch into `ssh <host> wx-db --root <remote_root> ingest`.
    // Single-quote the remote binary and root path so the remote login shell cannot interpret metacharacters.
    let remote_cmd = format!(
        "{} --root {} ingest",
        shell_single_quote(remote_bin),
        shell_single_quote(remote_root)
    );
    let mut delivered = 0usize;
    for batch in &batches {
        let input = File::open(batch)?;
        let out = Command::new("ssh")
            .args(["-T", "-o", "BatchMode=yes", "--", ssh_host, &remote_cmd])
            .stdin(Stdio::from(input))
            .output()
            .context("failed to execute `ssh`")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let detail = stderr.trim();
            bail!(
                "remote ingest failed for {} ({}: {}); keeping remaining spool for retry",
                batch.display(),
                out.status,
                detail.chars().take(400).collect::<String>()
            );
        }
        fs::remove_file(batch)?;
        delivered += 1;
    }

    // Step 3: all outbox batches committed cleanly on Linux -> empty transient staged/ directory.
    if staged_dir.is_dir() {
        let _ = fs::remove_dir_all(&staged_dir);
        let _ = fs::create_dir_all(&staged_dir);
    }

    Ok(SyncReport {
        collected,
        batches_delivered: delivered,
    })
}

pub(crate) fn lock_spool(spool_dir: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(spool_dir.join("collect.lock"))?;
    f.lock_exclusive()
        .context("another wx-db wechat sync/collect is already running")?;
    Ok(f)
}

pub(crate) fn validate_ssh_host(host: &str) -> Result<&str> {
    let h = host.trim();
    ensure!(!h.is_empty(), "ssh_host must not be empty");
    ensure!(
        !h.starts_with('-'),
        "ssh_host must not start with '-' (option injection)"
    );
    ensure!(
        h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | ':')),
        "ssh_host contains disallowed characters"
    );
    Ok(h)
}

pub(crate) fn validate_remote_path<'a>(path: &'a str, field: &str) -> Result<&'a str> {
    let p = path.trim();
    ensure!(!p.is_empty(), "{field} must not be empty");
    ensure!(
        p.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | '~')),
        "{field} contains disallowed characters"
    );
    Ok(p)
}

pub(crate) fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub(crate) fn dir_has_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_file() || (p.is_dir() && dir_has_files(&p)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod sync_validation_tests {
    use super::*;

    #[test]
    fn rejects_ssh_option_and_shell_injection() {
        assert!(validate_ssh_host("-oProxyCommand=id").is_err());
        assert!(validate_ssh_host("host;id").is_err());
        assert!(validate_ssh_host("user@archive-host.local").is_ok());

        assert!(validate_remote_path("/data/wx-db; rm -rf /", "remote_root").is_err());
        assert!(validate_remote_path("/data/wx-db$(id)", "remote_root").is_err());
        assert!(validate_remote_path("/data/wx-db", "remote_root").is_ok());
        assert_eq!(shell_single_quote("/data/wx'db"), "'/data/wx'\\''db'");
    }
}
