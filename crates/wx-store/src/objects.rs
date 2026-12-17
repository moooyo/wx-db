//! Content-addressed immutable original files under `objects/<xx>/<sha256>`.
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicI64, Ordering},
    time::{Duration, SystemTime},
};

use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::db::{now_ms, ArchiveDb, ArchivePaths};

/// Threshold at which Linux switches from per-file `fsync` + per-shard `sync_dir` to a single
/// `syncfs(2)` barrier on `objects/` to avoid journal write amplification on small-blob batches.
#[cfg(target_os = "linux")]
const BATCH_SYNCFS_MIN_FILES: usize = 4;

/// Minimum interval between automatic `incoming/` orphan sweeps across batches.
const INCOMING_SWEEP_COOLDOWN_MS: i64 = 3600 * 1000;
static LAST_INCOMING_SWEEP_MS: AtomicI64 = AtomicI64::new(0);

pub use wx_protocol::wire::{sha256_bytes, validate_sha256};

/// Compute lowercase hex SHA-256 and byte length of a file by streaming.
pub fn sha256_file(path: &Path) -> Result<(String, u64)> {
    let mut f = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Canonical path for an immutable blob under `objects/<xx>/<sha256>`.
pub fn object_path(paths: &ArchivePaths, sha256: &str) -> Result<PathBuf> {
    validate_sha256(sha256)?;
    Ok(paths.objects_dir().join(&sha256[..2]).join(sha256))
}

/// Landing path for a blob uploaded via `rsync` under `incoming/<xx>/<sha256>`.
pub fn incoming_path(paths: &ArchivePaths, sha256: &str) -> Result<PathBuf> {
    validate_sha256(sha256)?;
    Ok(paths.incoming_dir().join(&sha256[..2]).join(sha256))
}

/// Atomically store in-memory bytes into `objects/<xx>/<sha256>`.
/// Returns `(sha256, bytes_len)`. Existing identical files are reused without overwrite.
pub fn put_bytes(paths: &ArchivePaths, bytes: &[u8]) -> Result<(String, u64)> {
    let (hash, len, touched_shard) = put_bytes_deferred_dir_sync(paths, bytes)?;
    if let Some(shard) = touched_shard {
        sync_dir(&paths.objects_dir().join(shard))?;
    }
    Ok((hash, len))
}

/// Write a single blob into `objects/<xx>/<sha256>` (syncing the file itself) and return the
/// touched 2-hex shard directory if newly installed so callers installing a batch can call
/// [`sync_shard_dirs`] once per shard instead of once per blob.
pub fn put_bytes_deferred_dir_sync(
    paths: &ArchivePaths,
    bytes: &[u8],
) -> Result<(String, u64, Option<String>)> {
    let hash = sha256_bytes(bytes);
    let (len, touched) = put_bytes_with_verified_sha_deferred_dir_sync(paths, &hash, bytes)?;
    Ok((hash, len, touched))
}

/// Same as [`put_bytes_deferred_dir_sync`] when the caller has already verified `sha256`.
pub fn put_bytes_with_verified_sha_deferred_dir_sync(
    paths: &ArchivePaths,
    sha256: &str,
    bytes: &[u8],
) -> Result<(u64, Option<String>)> {
    let dst = object_path(paths, sha256)?;
    if dst.exists() {
        return Ok((bytes.len() as u64, None));
    }
    let parent = dst.parent().expect("shard dir");
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(&dst) {
        Ok(_) => Ok((bytes.len() as u64, Some(sha256[..2].to_string()))),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok((bytes.len() as u64, None)),
        Err(e) => Err(e.error.into()),
    }
}

/// Tracks newly installed object files and touched shard directories across a batch so callers
/// issue one durability barrier at batch end (a single `syncfs(2)` on Linux for multi-file
/// batches, or parallel per-file `sync_all` + per-shard `sync_dir` elsewhere) instead of
/// `2 * N` serial `fsync` barriers.
#[derive(Default)]
pub struct BatchSyncTracker {
    files: Vec<PathBuf>,
    shards: HashSet<String>,
}

impl BatchSyncTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.shards.is_empty()
    }

    /// Stage an immutable blob into `objects/<xx>/<sha256>` without per-file `fsync`.
    /// Call [`BatchSyncTracker::flush`] before committing references into SQLite.
    pub fn put_bytes_staged(
        &mut self,
        paths: &ArchivePaths,
        bytes: &[u8],
    ) -> Result<(String, u64)> {
        let hash = sha256_bytes(bytes);
        let len = self.put_bytes_with_verified_sha_staged(paths, &hash, bytes)?;
        Ok((hash, len))
    }

    /// Stage a blob whose `sha256` digest was already verified by the caller.
    pub fn put_bytes_with_verified_sha_staged(
        &mut self,
        paths: &ArchivePaths,
        sha256: &str,
        bytes: &[u8],
    ) -> Result<u64> {
        let dst = object_path(paths, sha256)?;
        if dst.exists() {
            return Ok(bytes.len() as u64);
        }
        let parent = dst.parent().expect("shard dir");
        fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(bytes)?;
        match tmp.persist_noclobber(&dst) {
            Ok(_) => {
                self.files.push(dst);
                self.shards.insert(sha256[..2].to_string());
                Ok(bytes.len() as u64)
            }
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(bytes.len() as u64),
            Err(e) => Err(e.error.into()),
        }
    }

    /// Persist all staged files and shard directory entries with a single durability barrier
    /// (`syncfs` on Linux when batch size justifies it; parallel file+dir sync otherwise).
    pub fn flush(&mut self, paths: &ArchivePaths) -> Result<()> {
        if self.files.is_empty() && self.shards.is_empty() {
            return Ok(());
        }
        let files = std::mem::take(&mut self.files);
        let shards = std::mem::take(&mut self.shards);
        flush_installed_objects(paths, &files, &shards)
    }
}

/// Persist a set of newly installed object files and touched shard directories.
fn flush_installed_objects(
    paths: &ArchivePaths,
    files: &[PathBuf],
    shards: &HashSet<String>,
) -> Result<()> {
    if files.is_empty() && shards.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        if files.len() >= BATCH_SYNCFS_MIN_FILES || shards.len() >= 2 {
            if let Ok(dir_fd) = File::open(paths.objects_dir()) {
                if rustix::fs::syncfs(&dir_fd).is_ok() {
                    return Ok(());
                }
            }
        }
    }

    if files.len() <= 4 {
        for p in files {
            if let Ok(f) = File::open(p) {
                f.sync_all()?;
            }
        }
    } else {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 8)
            .min(files.len());
        let chunk_size = files.len().div_ceil(workers);
        std::thread::scope(|scope| -> Result<()> {
            let mut handles = Vec::with_capacity(workers);
            for chunk in files.chunks(chunk_size) {
                handles.push(scope.spawn(move || -> Result<()> {
                    for p in chunk {
                        if let Ok(f) = File::open(p) {
                            f.sync_all()?;
                        }
                    }
                    Ok(())
                }));
            }
            for h in handles {
                h.join()
                    .map_err(|_| anyhow::anyhow!("object file sync worker panicked"))??;
            }
            Ok(())
        })?;
    }
    sync_shard_dirs(paths, shards)
}

/// Sync each unique touched object shard directory once after a batch of [`put_bytes_deferred_dir_sync`].
pub fn sync_shard_dirs(paths: &ArchivePaths, shards: &HashSet<String>) -> Result<()> {
    if shards.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        if shards.len() >= 4 {
            if let Ok(dir_fd) = File::open(paths.objects_dir()) {
                if rustix::fs::syncfs(&dir_fd).is_ok() {
                    return Ok(());
                }
            }
        }
    }
    for shard in shards {
        sync_dir(&paths.objects_dir().join(shard))?;
    }
    Ok(())
}

/// Stream a local file into `objects/<xx>/<sha256>` atomically.
/// Hashes `src` first so already-archived files perform zero temp writes or fsyncs.
pub fn put_file(paths: &ArchivePaths, src: &Path) -> Result<(String, u64)> {
    let (hash, total) = sha256_file(src)
        .with_context(|| format!("failed to hash source {}", src.display()))?;
    let dst = object_path(paths, &hash)?;
    if dst.exists() {
        return Ok((hash, total));
    }
    let parent = dst.parent().expect("shard dir");
    fs::create_dir_all(parent)?;
    let mut reader =
        File::open(src).with_context(|| format!("failed to open source {}", src.display()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(&mut reader, &mut tmp)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(&dst) {
        Ok(_) => {
            sync_dir(parent)?;
            Ok((hash, total))
        }
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok((hash, total)),
        Err(e) => Err(e.error.into()),
    }
}

/// Atomically install a pre-verified temporary file into `objects/<xx>/<sha256>` with read-only
/// permissions (`0444` on Unix) and durable parent-directory sync.
pub fn install_verified_blob_file(
    paths: &ArchivePaths,
    sha256: &str,
    tmp_path: &Path,
) -> Result<()> {
    validate_sha256(sha256)?;
    let dst = object_path(paths, sha256)?;
    if dst.exists() {
        let _ = fs::remove_file(tmp_path);
        return Ok(());
    }
    let parent = dst.parent().expect("shard dir");
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(tmp_path, fs::Permissions::from_mode(0o444));
    }
    fs::rename(tmp_path, &dst)
        .with_context(|| format!("failed to install {sha256} into objects/"))?;
    sync_dir(parent)?;
    Ok(())
}

/// True only if `incoming/` contains at least one legacy 2-hex shard directory (ignoring
/// `incoming/uploads`), so steady-state HTTPS sync skips extra `stat()` syscalls per blob.
fn has_incoming_hex_shards(incoming_root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(incoming_root) else {
        return false;
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        if let Some(s) = name.to_str() {
            if s.len() == 2
                && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && ent.path().is_dir()
            {
                return true;
            }
        }
    }
    false
}

/// Outcome of [`install_batch_from_incoming`], separating objects already present in `objects/`
/// from objects newly moved out of `incoming/`.
#[derive(Debug, Default)]
pub struct InstallBatchResult {
    pub present: HashMap<String, u64>,
    pub newly_installed: usize,
}

/// Parallel batch presence check & optional legacy `incoming/<xx>/<sha>` installation.
///
/// In steady-state HTTPS sync (`incoming/` has no 2-hex shard directories), performs strictly one
/// `stat()` per referenced blob against `objects/<xx>/<sha>`.
pub fn install_batch_from_incoming(
    paths: &ArchivePaths,
    shas: &[String],
) -> Result<InstallBatchResult> {
    if shas.is_empty() {
        return Ok(InstallBatchResult::default());
    }
    for s in shas {
        validate_sha256(s)?;
    }
    let has_incoming_root = has_incoming_hex_shards(&paths.incoming_dir());

    type WorkerOut = Result<(Vec<(String, u64)>, Vec<PathBuf>, HashSet<String>)>;

    let process_chunk = |chunk: &[String]| -> WorkerOut {
        let mut local_present = Vec::with_capacity(chunk.len());
        let mut local_new_files = Vec::new();
        let mut local_shards = HashSet::new();
        for sha in chunk {
            let dst = object_path(paths, sha)?;
            if let Ok(meta) = fs::metadata(&dst) {
                if has_incoming_root {
                    let src = incoming_path(paths, sha)?;
                    if src.exists() {
                        let _ = fs::remove_file(&src);
                    }
                }
                local_present.push((sha.clone(), meta.len()));
                continue;
            }
            if !has_incoming_root {
                continue;
            }
            let src = incoming_path(paths, sha)?;
            if !src.exists() {
                continue;
            }
            let (actual, len) = sha256_file(&src)?;
            if actual != *sha {
                // Remove corrupt landing file so `rsync --size-only` re-uploads on retry
                // instead of deadlocking forever on a same-size corrupted file.
                let _ = fs::remove_file(&src);
                bail!(
                    "incoming blob {} failed SHA-256 check (got {})",
                    sha,
                    actual
                );
            }
            let parent = dst.parent().expect("shard dir");
            fs::create_dir_all(parent)?;
            fs::rename(&src, &dst)
                .with_context(|| format!("failed to install {} into objects/", sha))?;
            local_shards.insert(sha[..2].to_string());
            local_new_files.push(dst);
            local_present.push((sha.clone(), len));
        }
        Ok((local_present, local_new_files, local_shards))
    };

    let mut present = HashMap::with_capacity(shas.len());
    let mut new_files: Vec<PathBuf> = Vec::new();
    let mut touched_shards: HashSet<String> = HashSet::new();

    if shas.len() <= 4 {
        let (local_pres, local_files, local_sh) = process_chunk(shas)?;
        for (k, v) in local_pres {
            present.insert(k, v);
        }
        new_files = local_files;
        touched_shards = local_sh;
    } else {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 12)
            .min(shas.len());
        let chunk_size = shas.len().div_ceil(workers);
        std::thread::scope(|scope| -> Result<()> {
            let mut handles = Vec::with_capacity(workers);
            for chunk in shas.chunks(chunk_size) {
                handles.push(scope.spawn(move || process_chunk(chunk)));
            }
            for h in handles {
                let (local_pres, local_files, local_sh) = h
                    .join()
                    .map_err(|_| anyhow::anyhow!("blob install worker thread panicked"))??;
                for (k, v) in local_pres {
                    present.insert(k, v);
                }
                new_files.extend(local_files);
                touched_shards.extend(local_sh);
            }
            Ok(())
        })?;
    }

    let newly_installed = new_files.len();
    if newly_installed > 0 {
        flush_installed_objects(paths, &new_files, &touched_shards)?;
    }

    Ok(InstallBatchResult {
        present,
        newly_installed,
    })
}

/// Rate-limited wrapper around [`sweep_stale_incoming`] so steady-state syncs do not repeatedly
/// walk all 256 `incoming/` shard directories.
pub fn maybe_sweep_stale_incoming(paths: &ArchivePaths, max_age: Duration) -> Result<usize> {
    let now = now_ms();
    let prev = LAST_INCOMING_SWEEP_MS.load(Ordering::Relaxed);
    if prev != 0 && now.saturating_sub(prev) < INCOMING_SWEEP_COOLDOWN_MS {
        return Ok(0);
    }
    if LAST_INCOMING_SWEEP_MS
        .compare_exchange(prev, now, Ordering::SeqCst, Ordering::Relaxed)
        .is_err()
    {
        return Ok(0);
    }
    sweep_stale_incoming(paths, max_age)
}

/// Delete a file from `incoming/` if present (e.g. for blocklisted/purged hashes).
pub fn remove_incoming(paths: &ArchivePaths, sha256: &str) {
    if let Ok(p) = incoming_path(paths, sha256) {
        let _ = fs::remove_file(p);
    }
}

/// Delete a blob and any cached derivatives from disk (including `.thumb-*` variants).
pub fn remove_object_and_derivatives(paths: &ArchivePaths, sha256: &str) -> Result<()> {
    let dst = object_path(paths, sha256)?;
    if dst.exists() {
        fs::remove_file(&dst)?;
    }
    let deriv_shard = paths.derivatives_dir().join(&sha256[..2]);
    if deriv_shard.is_dir() {
        let prefix = format!("{sha256}.");
        if let Ok(entries) = fs::read_dir(&deriv_shard) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&prefix))
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
    Ok(())
}

/// Sweep unreferenced orphan files in `incoming/` older than `max_age` (skipping `.rsync-partial`).
pub fn sweep_stale_incoming(paths: &ArchivePaths, max_age: Duration) -> Result<usize> {
    let root = paths.incoming_dir();
    if !root.is_dir() {
        return Ok(0);
    }
    let now = SystemTime::now();
    let mut removed = 0usize;
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".rsync-partial" {
            continue;
        }
        let p = entry.path();
        if p.is_dir() {
            for sub in fs::read_dir(&p)? {
                let sub = sub?;
                let sp = sub.path();
                if sp.is_file() {
                    if let Ok(meta) = fs::metadata(&sp) {
                        if let Ok(modified) = meta.modified() {
                            if now.duration_since(modified).unwrap_or_default() > max_age
                                && fs::remove_file(&sp).is_ok()
                            {
                                removed += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(removed)
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub checked: usize,
    pub ok: usize,
    pub missing: Vec<String>,
    pub corrupt: Vec<String>,
}

/// Lock-free parallel SHA-256 verification of a pre-fetched list of `(sha256, expected_len)` blobs.
/// Does not hold `write.lock` so realtime sync and Web mutations never stall during integrity checks.
pub fn verify_blobs_parallel(
    paths: &ArchivePaths,
    blobs: &[(String, u64)],
) -> Result<VerifyReport> {
    if blobs.is_empty() {
        return Ok(VerifyReport {
            checked: 0,
            ok: 0,
            missing: Vec::new(),
            corrupt: Vec::new(),
        });
    }

    let check_chunk = |chunk: &[(String, u64)]| -> Result<(usize, Vec<String>, Vec<String>)> {
        let mut ok = 0usize;
        let mut missing = Vec::new();
        let mut corrupt = Vec::new();
        for (sha256, expected_len) in chunk {
            let p = object_path(paths, sha256)?;
            if !p.exists() {
                missing.push(sha256.clone());
                continue;
            }
            match sha256_file(&p) {
                Ok((actual, len)) if actual == *sha256 && len == *expected_len => {
                    ok += 1;
                }
                _ => {
                    corrupt.push(sha256.clone());
                }
            }
        }
        Ok((ok, missing, corrupt))
    };

    let (ok, missing, corrupt) = if blobs.len() <= 8 {
        check_chunk(blobs)?
    } else {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 8)
            .min(blobs.len());
        let chunk_size = blobs.len().div_ceil(workers);
        let mut total_ok = 0usize;
        let mut all_missing = Vec::new();
        let mut all_corrupt = Vec::new();
        std::thread::scope(|scope| -> Result<()> {
            let mut handles = Vec::with_capacity(workers);
            for chunk in blobs.chunks(chunk_size) {
                handles.push(scope.spawn(move || check_chunk(chunk)));
            }
            for h in handles {
                let (lok, lmis, lcor) = h
                    .join()
                    .map_err(|_| anyhow::anyhow!("verify worker thread panicked"))??;
                total_ok += lok;
                all_missing.extend(lmis);
                all_corrupt.extend(lcor);
            }
            Ok(())
        })?;
        (total_ok, all_missing, all_corrupt)
    };

    Ok(VerifyReport {
        checked: blobs.len(),
        ok,
        missing,
        corrupt,
    })
}

/// Lock-free three-phase archive integrity verification:
/// Phase 1+2 of lock-free verification: snapshot `present` blobs read-only and hash them in parallel
/// without acquiring `write.lock`.
pub fn verify_blobs_readonly(root: &Path) -> Result<VerifyReport> {
    let ro = ArchiveDb::open_readonly(root)?;
    let paths = ro.paths().clone();
    let blobs = ro.list_present_blobs()?;
    drop(ro);
    verify_blobs_parallel(&paths, &blobs)
}

/// Phase 3 of verification: persist `last_verify_ms` and `corrupt_blobs` into `archive.db`.
pub fn commit_verify_report(db: &ArchiveDb, rep: &VerifyReport) -> Result<()> {
    let mut bad_set = BTreeSet::new();
    for s in &rep.missing {
        bad_set.insert(s.clone());
    }
    for s in &rep.corrupt {
        bad_set.insert(s.clone());
    }

    let mut state = db.load_local_state()?;
    state.last_verify_ms = Some(now_ms());
    state.corrupt_blobs = bad_set;
    db.save_local_state(&state)?;
    Ok(())
}

/// 1. Read-only snapshot of `present` blobs (zero `write.lock`).
/// 2. Parallel SHA-256 verification across CPU cores (zero `write.lock`).
/// 3. Brief `write.lock` acquisition to persist `last_verify_ms` and `corrupt_blobs`.
pub fn verify_all_lock_free(root: &Path) -> Result<VerifyReport> {
    let rep = verify_blobs_readonly(root)?;
    let db = ArchiveDb::open(root)?;
    commit_verify_report(&db, &rep)?;
    Ok(rep)
}

/// Walk all `present` blobs in `archive.db`, verify SHA-256 on disk, and persist corrupt/missing
/// hashes into `archive.db`.
pub fn verify_all(db: &ArchiveDb) -> Result<VerifyReport> {
    let blobs = db.list_present_blobs()?;
    let rep = verify_blobs_parallel(db.paths(), &blobs)?;
    commit_verify_report(db, &rep)?;
    Ok(rep)
}

#[derive(Debug, Clone, Serialize)]
pub struct RepairReport {
    pub sha256: String,
    pub bytes: u64,
    pub parked_suspect: Option<String>,
}

/// Replace a missing or corrupt object with a verified replacement file.
///
/// The replacement's SHA-256 must match a registered `present` blob in `archive.db`.
/// Any existing damaged file is parked under `suspect/` before atomic replacement.
pub fn repair_blob(db: &ArchiveDb, replacement: &Path) -> Result<RepairReport> {
    let (sha256, len) = sha256_file(replacement)?;
    let expected = db.blob_status_and_len(&sha256)?;
    let Some((status, expected_len)) = expected else {
        bail!("blob {sha256} is not registered in archive.db");
    };
    ensure!(
        status == "present",
        "blob {sha256} has status {status:?} (expected 'present')"
    );
    ensure!(
        len == expected_len,
        "replacement length {len} does not match recorded length {expected_len}"
    );

    let dst = object_path(db.paths(), &sha256)?;
    let parent = dst.parent().expect("shard dir");
    fs::create_dir_all(parent)?;

    // Copy verified bytes into a sibling temp file first.
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    let mut src = File::open(replacement)?;
    io::copy(&mut src, &mut tmp)?;
    tmp.as_file().sync_all()?;

    // Park damaged existing file under suspect/ if present.
    let mut parked_suspect = None;
    if dst.exists() {
        let suspect_dir = db.paths().root().join("suspect");
        fs::create_dir_all(&suspect_dir)?;
        let parked = suspect_dir.join(format!("{sha256}-{}", now_ms()));
        fs::rename(&dst, &parked)?;
        parked_suspect = Some(parked.display().to_string());
    }

    tmp.persist(&dst)?;
    sync_dir(parent)?;

    let mut state = db.load_local_state()?;
    state.corrupt_blobs.remove(&sha256);
    db.save_local_state(&state)?;

    Ok(RepairReport {
        sha256,
        bytes: len,
        parked_suspect,
    })
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        if let Ok(f) = File::open(dir) {
            let _ = f.sync_all();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_batch_removes_corrupt_incoming_blob_to_unblock_rsync_retry() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = ArchivePaths::new(tmp.path());
        fs::create_dir_all(paths.objects_dir())?;
        fs::create_dir_all(paths.incoming_dir())?;

        let expected_sha = sha256_bytes(b"good-payload");
        let bad_path = incoming_path(&paths, &expected_sha)?;
        fs::create_dir_all(bad_path.parent().unwrap())?;
        // Same-size corrupted payload (would be skipped by `rsync --size-only` if left behind!)
        fs::write(&bad_path, b"xxxx-payload")?;

        let res = install_batch_from_incoming(&paths, &[expected_sha]);
        assert!(res.is_err());
        assert!(
            !bad_path.exists(),
            "corrupt incoming file must be removed so rsync --size-only re-uploads on retry"
        );
        Ok(())
    }

    #[test]
    fn install_batch_separates_already_present_from_newly_installed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = ArchivePaths::new(tmp.path());
        fs::create_dir_all(paths.objects_dir())?;

        let mut tracker = BatchSyncTracker::new();
        let (sha1, _) = tracker.put_bytes_staged(&paths, b"already-in-objects")?;
        tracker.flush(&paths)?;

        let res = install_batch_from_incoming(&paths, std::slice::from_ref(&sha1))?;
        assert_eq!(res.present.get(&sha1), Some(&18));
        assert_eq!(
            res.newly_installed, 0,
            "already-present objects must not count as newly installed from incoming/"
        );

        let sha2 = sha256_bytes(b"from-incoming");
        let inc = incoming_path(&paths, &sha2)?;
        fs::create_dir_all(inc.parent().unwrap())?;
        fs::write(&inc, b"from-incoming")?;

        let res2 = install_batch_from_incoming(&paths, &[sha1.clone(), sha2.clone()])?;
        assert_eq!(res2.present.len(), 2);
        assert_eq!(res2.newly_installed, 1);
        assert!(!inc.exists());
        Ok(())
    }

    #[test]
    fn remove_object_and_derivatives_deletes_all_thumb_variants() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = ArchivePaths::new(tmp.path());
        fs::create_dir_all(paths.objects_dir())?;

        let (sha, _) = put_bytes(&paths, b"sensitive-image")?;
        let (other_sha, _) = put_bytes(&paths, b"other-image")?;
        let deriv_dir = paths.derivatives_dir().join(&sha[..2]);
        fs::create_dir_all(&deriv_dir)?;

        let victim_files = [
            format!("{sha}.webp"),
            format!("{sha}.ogg"),
            format!("{sha}.thumb-240.v2.jpg"),
            format!("{sha}.thumb-480.v2.webp"),
            format!("{sha}.thumb-800.v2.jpg"),
        ];
        for name in &victim_files {
            fs::write(deriv_dir.join(name), b"cached")?;
        }
        let unrelated = deriv_dir.join(format!("{other_sha}.thumb-240.v2.jpg"));
        fs::write(&unrelated, b"keep-me")?;

        remove_object_and_derivatives(&paths, &sha)?;

        assert!(!object_path(&paths, &sha)?.exists());
        for name in &victim_files {
            assert!(
                !deriv_dir.join(name).exists(),
                "expected derivative {name} to be deleted on purge"
            );
        }
        assert!(unrelated.exists(), "unrelated derivative must stay intact");
        Ok(())
    }

    #[test]
    fn sweep_stale_incoming_removes_abandoned_upload_parts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = ArchivePaths::new(tmp.path());
        let uploads_dir = paths.incoming_dir().join("uploads");
        fs::create_dir_all(&uploads_dir)?;
        let part = uploads_dir.join(format!("{}.part", "a".repeat(64)));
        fs::write(&part, b"partial-upload")?;

        // Zero max_age sweeps any existing `.part` file immediately.
        let removed = sweep_stale_incoming(&paths, Duration::ZERO)?;
        assert_eq!(removed, 1);
        assert!(!part.exists());
        Ok(())
    }
}
