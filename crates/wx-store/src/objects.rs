//! Content-addressed immutable original files under `objects/<xx>/<sha256>`.
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicI64, AtomicU64, Ordering},
        Mutex, OnceLock,
    },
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

/// Canonicalized `objects/<xx>` shard directories whose parent `objects/` and archive `root/`
/// directory entries have already been durably synced in this process.
static CONFIRMED_SHARD_DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn confirmed_shard_dirs() -> &'static Mutex<HashSet<PathBuf>> {
    CONFIRMED_SHARD_DIRS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub use wx_protocol::wire::{sha256_bytes, validate_sha256};

/// Compute lowercase hex SHA-256 and byte length by streaming from `r`.
fn sha256_reader(r: &mut impl Read) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Stream `src` into `dst` while computing the SHA-256 digest and byte length of the copied bytes.
fn copy_and_hash(src: &mut impl Read, dst: &mut impl Write) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Create `dir` (and any missing parents) and restrict `dir` to owner-only (`0o700`) on Unix.
fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Create a private temporary file in `dir` restricted to `0o600` on Unix.
fn create_private_tempfile_in(dir: &Path) -> Result<tempfile::NamedTempFile> {
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600))?;
    }
    Ok(tmp)
}

/// Unlink a symlink without following it or touching its target (handles Windows dir symlinks too).
fn unlink_symlink(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(e) => {
            if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
                fs::remove_dir(path)
            } else {
                Err(e)
            }
        }
        #[cfg(not(windows))]
        Err(e) => Err(e),
    }
}

/// Compute lowercase hex SHA-256 and byte length of a file by streaming.
pub fn sha256_file(path: &Path) -> Result<(String, u64)> {
    let mut f = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    sha256_reader(&mut f)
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
/// Returns `(sha256, bytes_len)`. An existing object is reused without rewriting its bytes.
pub fn put_bytes(paths: &ArchivePaths, bytes: &[u8]) -> Result<(String, u64)> {
    let mut batch = BatchSyncTracker::new();
    let result = batch.put_bytes_staged(paths, bytes)?;
    batch.flush(paths)?;
    Ok(result)
}

/// Tracks newly installed object files and touched shard directories across a batch so callers
/// issue one durability barrier at batch end (a single `syncfs(2)` on Linux for multi-file
/// batches, or parallel per-file `sync_all` + per-shard `sync_dir` elsewhere) instead of
/// `2 * N` serial `fsync` barriers.
#[derive(Default)]
pub struct BatchSyncTracker {
    staged: HashMap<String, Option<tempfile::TempPath>>,
}

/// Proof of a successful object barrier for the current ingest.
#[derive(Default)]
pub struct ConfirmedObjects(pub(crate) HashSet<String>);

impl BatchSyncTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Write to a private temporary file. The final object names are not installed until flush.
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
        if !self.staged.contains_key(sha256) {
            let tmp = if dst.try_exists()? {
                None
            } else {
                let parent = dst.parent().expect("shard dir");
                ensure_private_dir(parent)?;
                let mut tmp = create_private_tempfile_in(parent)?;
                tmp.write_all(bytes)?;
                Some(tmp.into_temp_path())
            };
            self.staged.insert(sha256.to_owned(), tmp);
        }
        Ok(bytes.len() as u64)
    }

    /// Publish the complete batch and make its paths durable. Even an installation race
    /// against another publisher requires confirmation: the winner may not have synced yet.
    pub fn flush(&mut self, paths: &ArchivePaths) -> Result<()> {
        self.flush_confirmed(paths).map(|_| ())
    }

    pub fn flush_confirmed(&mut self, paths: &ArchivePaths) -> Result<ConfirmedObjects> {
        let staged = std::mem::take(&mut self.staged);
        let mut files = Vec::with_capacity(staged.len());
        let mut shas = HashSet::with_capacity(staged.len());
        for (sha, tmp) in staged {
            let dst = object_path(paths, &sha)?;
            if let Some(tmp) = tmp {
                publish_noclobber(tmp, &dst)?;
            }
            files.push(dst);
            shas.insert(sha);
        }
        sync_object_files(paths, &files)?;
        Ok(ConfirmedObjects(shas))
    }
}

/// Confirm objects whose durability has not already been established. Sync the shard
/// entries as well as the files: after a crash, an unsynced directory can lose both.
pub fn sync_object_files(paths: &ArchivePaths, files: &[PathBuf]) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let shards: HashSet<_> = files
        .iter()
        .map(|p| p.parent().expect("object shard"))
        .collect();
    #[cfg(target_os = "linux")]
    {
        if files.len() >= BATCH_SYNCFS_MIN_FILES || shards.len() >= 2 {
            for file in files {
                // syncfs acts on the filesystem, not the path; do not confirm a vanished object.
                fs::metadata(file)?;
            }
            rustix::fs::syncfs(File::open(paths.objects_dir())?)?;
            let canonical_shards: Vec<PathBuf> = shards
                .iter()
                .map(|s| fs::canonicalize(s).unwrap_or_else(|_| s.to_path_buf()))
                .collect();
            let mut confirmed = confirmed_shard_dirs()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            confirmed.extend(canonical_shards);
            return Ok(());
        }
    }

    if files.len() <= 4 {
        for p in files {
            File::open(p)?.sync_all()?;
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
                        File::open(p)?.sync_all()?;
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
    for shard in &shards {
        sync_dir(shard)?;
    }
    let canonical_shards: Vec<PathBuf> = shards
        .iter()
        .map(|s| fs::canonicalize(s).unwrap_or_else(|_| s.to_path_buf()))
        .collect();
    let needs_parent_sync = {
        let confirmed = confirmed_shard_dirs()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        canonical_shards.iter().any(|s| !confirmed.contains(s))
    };
    if needs_parent_sync {
        sync_dir(&paths.objects_dir())?;
        sync_dir(paths.root())?;
        let mut confirmed = confirmed_shard_dirs()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        confirmed.extend(canonical_shards);
    }
    Ok(())
}

/// Stream a local file into `objects/<xx>/<sha256>` atomically.
/// Opens `src` once, hashes first so already-archived files are not copied again,
/// and re-verifies the SHA-256 of the exact copied byte stream prior to publication.
pub fn put_file(paths: &ArchivePaths, src: &Path) -> Result<(String, u64)> {
    let mut f =
        File::open(src).with_context(|| format!("failed to open source {}", src.display()))?;
    let (hash, total) = sha256_reader(&mut f)
        .with_context(|| format!("failed to hash source {}", src.display()))?;
    let dst = object_path(paths, &hash)?;
    if !dst.try_exists()? {
        let parent = dst.parent().expect("shard dir");
        ensure_private_dir(parent)?;
        let mut tmp = create_private_tempfile_in(parent)?;
        f.seek(SeekFrom::Start(0))?;
        let (copied_hash, copied_total) = copy_and_hash(&mut f, &mut tmp)?;
        ensure!(
            copied_hash == hash && copied_total == total,
            "source file {} changed while copying (expected {hash}/{total}B, got {copied_hash}/{copied_total}B)",
            src.display()
        );
        tmp.flush()?;
        publish_verified_blob_temp(paths, &hash, tmp.into_temp_path())?;
    } else {
        sync_object_files(paths, &[dst])?;
    }
    Ok((hash, total))
}

/// Move a verified file into an immutable object name, then confirm the winning file and
/// directory entries. First take ownership in a private path so a resumable upload cannot
/// keep a writable alias to the object, even if the publisher exits during installation.
pub fn install_verified_blob_file(paths: &ArchivePaths, sha256: &str, src: &Path) -> Result<bool> {
    let dst = object_path(paths, sha256)?;
    publish_verified_blob_temp(paths, sha256, take_private(src, &dst)?)
}

/// Publish a privately staged, verified upload without replacing an existing object.
pub fn publish_verified_blob_temp(
    paths: &ArchivePaths,
    sha256: &str,
    tmp: tempfile::TempPath,
) -> Result<bool> {
    let dst = object_path(paths, sha256)?;
    let existed = publish_noclobber(tmp, &dst)?;
    sync_object_files(paths, &[dst])?;
    Ok(existed)
}

fn take_private(src: &Path, dst: &Path) -> Result<tempfile::TempPath> {
    let src_meta =
        fs::symlink_metadata(src).with_context(|| format!("failed to inspect {}", src.display()))?;
    ensure!(
        src_meta.file_type().is_file(),
        "refusing to take non-regular file {}",
        src.display()
    );
    let parent = dst.parent().expect("shard dir");
    ensure_private_dir(parent)?;
    let private = create_private_tempfile_in(parent)?.into_temp_path();
    fs::rename(src, &private)?;
    // Re-verify after moving into the private shard directory in case `src` was raced with a symlink.
    let private_meta = fs::symlink_metadata(&private)?;
    if !private_meta.file_type().is_file() {
        if private_meta.file_type().is_symlink() {
            let _ = unlink_symlink(&private);
        }
        bail!(
            "refusing to stage non-regular file moved from {}",
            src.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&private, fs::Permissions::from_mode(0o600))?;
    }
    Ok(private)
}

fn publish_noclobber(tmp: tempfile::TempPath, dst: &Path) -> Result<bool> {
    let meta = fs::symlink_metadata(&tmp)?;
    ensure!(
        meta.file_type().is_file(),
        "refusing to publish non-regular staged object"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o400))?;
    }
    match tmp.persist_noclobber(dst) {
        Ok(()) => Ok(false),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(true),
        Err(e) => Err(e.error.into()),
    }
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
                && ent.file_type().is_ok_and(|ft| ft.is_dir())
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
/// Objects not already confirmed by this batch or registered as present require a barrier,
/// including files left by a failed or interrupted installation.
pub fn install_batch_from_incoming(
    paths: &ArchivePaths,
    shas: &[String],
    confirmed: &HashSet<String>,
) -> Result<InstallBatchResult> {
    if shas.is_empty() {
        return Ok(InstallBatchResult::default());
    }
    for s in shas {
        validate_sha256(s)?;
    }
    let has_incoming_root = has_incoming_hex_shards(&paths.incoming_dir());

    type WorkerOut = Result<(Vec<(String, u64)>, Vec<PathBuf>, usize)>;

    let process_chunk = |chunk: &[String]| -> WorkerOut {
        let mut local_present = Vec::with_capacity(chunk.len());
        let mut unconfirmed = Vec::new();
        let mut installed = 0;
        for sha in chunk {
            let dst = object_path(paths, sha)?;
            match fs::metadata(&dst) {
                Ok(meta) => {
                    if has_incoming_root {
                        let src = incoming_path(paths, sha)?;
                        if let Ok(src_meta) = fs::symlink_metadata(&src) {
                            if src_meta.file_type().is_symlink() {
                                let _ = unlink_symlink(&src);
                            } else if src_meta.file_type().is_file() {
                                let _ = fs::remove_file(&src);
                            }
                        }
                    }
                    local_present.push((sha.clone(), meta.len()));
                    if !confirmed.contains(sha) {
                        unconfirmed.push(dst);
                    }
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            if !has_incoming_root {
                continue;
            }
            let src = incoming_path(paths, sha)?;
            let src_meta = match fs::symlink_metadata(&src) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            if !src_meta.file_type().is_file() {
                if src_meta.file_type().is_symlink() {
                    let _ = unlink_symlink(&src);
                }
                bail!(
                    "incoming blob {} is not a regular file (refusing symlink or special file)",
                    sha
                );
            }
            // Move into a private temp path inside objects/<xx>/ BEFORE hashing to eliminate
            // hash-before-take TOCTOU and external chmod via symlink.
            let private = take_private(&src, &dst)
                .with_context(|| format!("failed to stage {sha} into objects/"))?;
            let (actual, len) = sha256_file(&private)?;
            if actual != *sha {
                // Dropping `private` removes the corrupt temp file while `src` has already been
                // moved out of `incoming/`, so `rsync --size-only` re-uploads cleanly on retry.
                bail!(
                    "incoming blob {} failed SHA-256 check (got {})",
                    sha,
                    actual
                );
            }
            let existed = publish_noclobber(private, &dst)
                .with_context(|| format!("failed to install {sha} into objects/"))?;
            installed += usize::from(!existed);
            unconfirmed.push(dst);
            local_present.push((sha.clone(), len));
        }
        Ok((local_present, unconfirmed, installed))
    };

    let mut present = HashMap::with_capacity(shas.len());
    let mut unconfirmed = Vec::new();
    let mut newly_installed = 0;

    if shas.len() <= 4 {
        let (local_pres, local_files, installed) = process_chunk(shas)?;
        present.extend(local_pres);
        unconfirmed = local_files;
        newly_installed = installed;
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
                let (local_pres, local_files, installed) = h
                    .join()
                    .map_err(|_| anyhow::anyhow!("blob install worker thread panicked"))??;
                present.extend(local_pres);
                unconfirmed.extend(local_files);
                newly_installed += installed;
            }
            Ok(())
        })?;
    }

    sync_object_files(paths, &unconfirmed)?;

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
/// Never follows symlinks: unexpected symlinks inside `incoming/` are unlinked directly without
/// recursing into or touching targets outside `incoming/`.
pub fn sweep_stale_incoming(paths: &ArchivePaths, max_age: Duration) -> Result<usize> {
    let root = paths.incoming_dir();
    let Ok(root_meta) = fs::symlink_metadata(&root) else {
        return Ok(0);
    };
    if !root_meta.file_type().is_dir() {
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
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            if unlink_symlink(&p).is_ok() {
                removed += 1;
            }
            continue;
        }
        if ft.is_dir() {
            for sub in fs::read_dir(&p)? {
                let sub = sub?;
                let sp = sub.path();
                let Ok(sub_meta) = fs::symlink_metadata(&sp) else {
                    continue;
                };
                let sub_ft = sub_meta.file_type();
                if sub_ft.is_symlink() {
                    if unlink_symlink(&sp).is_ok() {
                        removed += 1;
                    }
                    continue;
                }
                if sub_ft.is_file() {
                    if let Ok(modified) = sub_meta.modified() {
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
    verify_blobs_parallel_with_progress(paths, blobs, |_, _| {})
}

/// Lock-free parallel SHA-256 verification with `(done, total)` progress reporting.
pub fn verify_blobs_parallel_with_progress<F: Fn(u64, u64) + Sync>(
    paths: &ArchivePaths,
    blobs: &[(String, u64)],
    on_progress: F,
) -> Result<VerifyReport> {
    let total = blobs.len() as u64;
    on_progress(0, total);
    if blobs.is_empty() {
        return Ok(VerifyReport {
            checked: 0,
            ok: 0,
            missing: Vec::new(),
            corrupt: Vec::new(),
        });
    }

    let checked = AtomicU64::new(0);
    let on_progress_ref = &on_progress;
    let checked_ref = &checked;
    let check_chunk = |chunk: &[(String, u64)]| -> Result<(usize, Vec<String>, Vec<String>)> {
        let mut ok = 0usize;
        let mut missing = Vec::new();
        let mut corrupt = Vec::new();
        for (sha256, expected_len) in chunk {
            let p = object_path(paths, sha256)?;
            if !p.exists() {
                missing.push(sha256.clone());
            } else {
                match sha256_file(&p) {
                    Ok((actual, len)) if actual == *sha256 && len == *expected_len => {
                        ok += 1;
                    }
                    _ => {
                        corrupt.push(sha256.clone());
                    }
                }
            }
            let done = checked_ref.fetch_add(1, Ordering::Relaxed) + 1;
            on_progress_ref(done, total);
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
            let check_chunk = &check_chunk;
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
    verify_blobs_readonly_with_progress(root, |_, _| {})
}

/// Phase 1+2 of lock-free verification with `(done, total)` progress reporting.
pub fn verify_blobs_readonly_with_progress<F: Fn(u64, u64) + Sync>(
    root: &Path,
    on_progress: F,
) -> Result<VerifyReport> {
    let ro = ArchiveDb::open_readonly(root)?;
    let paths = ro.paths().clone();
    let blobs = ro.list_present_blobs()?;
    drop(ro);
    verify_blobs_parallel_with_progress(&paths, &blobs, on_progress)
}

/// Phase 3 of verification: persist `last_verify_ms` and `corrupt_blobs` into `archive.db`.
pub fn commit_verify_report(db: &ArchiveDb, rep: &VerifyReport) -> Result<()> {
    let mut candidates = BTreeSet::new();
    for s in &rep.missing {
        candidates.insert(s.clone());
    }
    for s in &rep.corrupt {
        candidates.insert(s.clone());
    }

    // Re-check current blob status under the write connection so blobs concurrently purged
    // or deleted after the lock-free scan are not recorded as corrupt.
    let bad_set = if candidates.is_empty() {
        BTreeSet::new()
    } else {
        let list: Vec<String> = candidates.into_iter().collect();
        db.registered_present_blobs(&list)?.into_iter().collect()
    };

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
    let mut src = File::open(replacement)
        .with_context(|| format!("failed to open replacement {}", replacement.display()))?;
    let (sha256, len) = sha256_reader(&mut src)?;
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
    ensure_private_dir(parent)?;

    // Copy and re-hash from the single open handle into a sibling private temp file.
    let mut tmp = create_private_tempfile_in(parent)?;
    src.seek(SeekFrom::Start(0))?;
    let (copied_sha, copied_len) = copy_and_hash(&mut src, &mut tmp)?;
    ensure!(
        copied_sha == sha256 && copied_len == len,
        "replacement file {} changed while copying (expected {sha256}/{len}B, got {copied_sha}/{copied_len}B)",
        replacement.display()
    );
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o400))?;
    }

    // Park damaged existing file under suspect/ if present.
    let mut parked_suspect = None;
    if dst.exists() {
        let suspect_dir = db.paths().root().join("suspect");
        ensure_private_dir(&suspect_dir)?;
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
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_objects_are_private_and_dropping_a_batch_does_not_publish() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = ArchivePaths::new(tmp.path());
        let bytes = b"private staged object";
        let mut batch = BatchSyncTracker::new();
        let (sha, _) = batch.put_bytes_staged(&paths, bytes)?;
        let dst = object_path(&paths, &sha)?;
        assert!(!dst.exists());
        drop(batch);
        assert_eq!(fs::read_dir(dst.parent().unwrap())?.count(), 0);

        let mut batch = BatchSyncTracker::new();
        batch.put_bytes_staged(&paths, bytes)?;
        assert!(batch.flush_confirmed(&paths)?.0.contains(&sha));
        assert_eq!(fs::read(&dst)?, bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dst)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o400, "batch-published objects must be owner read-only 0o400");
        }
        Ok(())
    }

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

        let res = install_batch_from_incoming(&paths, &[expected_sha], &HashSet::new());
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
        let confirmed = tracker.flush_confirmed(&paths)?;

        let res = install_batch_from_incoming(&paths, std::slice::from_ref(&sha1), &confirmed.0)?;
        assert_eq!(res.present.get(&sha1), Some(&18));
        assert_eq!(
            res.newly_installed, 0,
            "already-present objects must not count as newly installed from incoming/"
        );

        let sha2 = sha256_bytes(b"from-incoming");
        let inc = incoming_path(&paths, &sha2)?;
        fs::create_dir_all(inc.parent().unwrap())?;
        fs::write(&inc, b"from-incoming")?;

        let res2 = install_batch_from_incoming(&paths, &[sha1, sha2], &confirmed.0)?;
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

    #[test]
    fn commit_verify_report_skips_concurrently_purged_and_deleted_blobs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        let (sha_present_missing, len1) = put_bytes(db.paths(), b"still-present-but-missing")?;
        let (sha_purged, len2) = put_bytes(db.paths(), b"concurrently-purged")?;
        let (sha_deleted, len3) = put_bytes(db.paths(), b"concurrently-deleted")?;

        let now = now_ms();
        for (sha, len) in [
            (&sha_present_missing, len1),
            (&sha_purged, len2),
            (&sha_deleted, len3),
        ] {
            db.conn().execute(
                "INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
                 VALUES (?1, ?2, 'application/octet-stream', 'file', 'present', ?3)",
                rusqlite::params![sha, len as i64, now],
            )?;
        }

        // Simulate lock-free phase 1+2 seeing all three missing/corrupt on disk, followed by
        // concurrent purge/delete before phase 3 acquires the write lock.
        fs::remove_file(object_path(db.paths(), &sha_present_missing)?)?;
        let rep = VerifyReport {
            checked: 3,
            ok: 0,
            missing: vec![sha_present_missing.clone(), sha_purged.clone()],
            corrupt: vec![sha_deleted.clone()],
        };

        db.purge_blob(&sha_purged, "test", false)?;
        db.conn()
            .execute("DELETE FROM blobs WHERE sha256 = ?1", [&sha_deleted])?;

        commit_verify_report(&db, &rep)?;
        let state = db.load_local_state()?;
        assert!(state.last_verify_ms.is_some());
        assert_eq!(
            state.corrupt_blobs,
            BTreeSet::from([sha_present_missing]),
            "only blobs still registered with status='present' may be recorded as corrupt"
        );
        Ok(())
    }

    #[test]
    fn sync_object_files_tracks_confirmed_shard_dirs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = ArchivePaths::new(tmp.path());
        fs::create_dir_all(paths.objects_dir())?;

        let mut batch1 = BatchSyncTracker::new();
        let (sha1, _) = batch1.put_bytes_staged(&paths, b"shard-durability-first")?;
        let shard1 = fs::canonicalize(object_path(&paths, &sha1)?.parent().unwrap())?;
        assert!(
            !confirmed_shard_dirs()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&shard1),
            "shard must not be marked confirmed before sync_object_files completes"
        );
        batch1.flush_confirmed(&paths)?;
        assert!(
            confirmed_shard_dirs()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&shard1),
            "shard must be marked confirmed after parent dirs are synced"
        );

        // Subsequent flush into the same archive succeeds while reusing the confirmed shard entry.
        let mut batch2 = BatchSyncTracker::new();
        let (sha2, _) = batch2.put_bytes_staged(&paths, b"shard-durability-second")?;
        batch2.flush_confirmed(&paths)?;
        assert!(object_path(&paths, &sha2)?.is_file());
        Ok(())
    }

    #[test]
    fn verify_blobs_with_progress_reports_all_outcomes_including_parallel() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = ArchiveDb::init(tmp.path(), "personal")?;
        let now = now_ms();

        // Create 12 blobs (> 8 to exercise the parallel worker pool):
        // 10 valid, 1 missing on disk, 1 corrupted on disk.
        let mut shas = Vec::new();
        for i in 0..12u32 {
            let payload = format!("verify-progress-blob-{i:02}");
            let (sha, len) = put_bytes(db.paths(), payload.as_bytes())?;
            db.conn().execute(
                "INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
                 VALUES (?1, ?2, 'application/octet-stream', 'file', 'present', ?3)",
                rusqlite::params![sha, len as i64, now],
            )?;
            shas.push((sha, len));
        }

        // Delete one blob to simulate missing.
        fs::remove_file(object_path(db.paths(), &shas[10].0)?)?;
        // Overwrite one blob to simulate corruption.
        let corrupt_path = object_path(db.paths(), &shas[11].0)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&corrupt_path, fs::Permissions::from_mode(0o644))?;
        }
        fs::write(&corrupt_path, b"corrupted-bytes-xx")?;

        let events: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
        let rep = verify_blobs_readonly_with_progress(tmp.path(), |done, total| {
            events.lock().unwrap().push((done, total));
        })?;
        assert_eq!(rep.checked, 12);
        assert_eq!(rep.ok, 10);
        assert_eq!(rep.missing, vec![shas[10].0.clone()]);
        assert_eq!(rep.corrupt, vec![shas[11].0.clone()]);

        let recorded = events.into_inner().unwrap();
        assert_eq!(recorded.first(), Some(&(0, 12)));
        assert_eq!(recorded.len(), 13, "expected initial (0, 12) plus 12 per-blob updates");
        assert!(recorded.iter().all(|&(_, total)| total == 12));
        let mut dones: Vec<u64> = recorded.iter().map(|&(d, _)| d).collect();
        dones.sort_unstable();
        assert_eq!(dones, (0..=12).collect::<Vec<u64>>());

        // Empty blob slice still fires initial (0, 0) cleanly.
        let empty_events: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
        let empty_rep = verify_blobs_parallel_with_progress(db.paths(), &[], |done, total| {
            empty_events.lock().unwrap().push((done, total));
        })?;
        assert_eq!(empty_rep.checked, 0);
        assert_eq!(empty_events.into_inner().unwrap(), vec![(0, 0)]);
        Ok(())
    }

    /// Helper that creates a symlink in tests, returning `Ok(false)` on Windows when the process
    /// lacks `SeCreateSymbolicLinkPrivilege` (Developer Mode disabled).
    fn try_create_symlink(target: &Path, link: &Path, is_dir: bool) -> Result<bool> {
        #[cfg(unix)]
        {
            let _ = is_dir;
            std::os::unix::fs::symlink(target, link)?;
            Ok(true)
        }
        #[cfg(windows)]
        {
            let res = if is_dir {
                std::os::windows::fs::symlink_dir(target, link)
            } else {
                std::os::windows::fs::symlink_file(target, link)
            };
            match res {
                Ok(()) => Ok(true),
                Err(e)
                    if e.kind() == io::ErrorKind::PermissionDenied
                        || e.raw_os_error() == Some(1314) =>
                {
                    Ok(false)
                }
                Err(e) => Err(e.into()),
            }
        }
    }

    #[test]
    fn sweep_stale_incoming_unlinks_symlinks_without_deleting_external_targets() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = ArchivePaths::new(tmp.path().join("archive"));
        let external_dir = tmp.path().join("external");
        fs::create_dir_all(&external_dir)?;
        let external_victim = external_dir.join("do-not-delete.txt");
        fs::write(&external_victim, b"precious-external-data")?;
        let external_file = tmp.path().join("external-file.txt");
        fs::write(&external_file, b"precious-single-file")?;

        let shard = paths.incoming_dir().join("aa");
        fs::create_dir_all(&shard)?;

        let dir_link = paths.incoming_dir().join("evil-dir-link");
        if !try_create_symlink(&external_dir, &dir_link, true)? {
            return Ok(());
        }
        let file_link = shard.join("evil-file-link");
        assert!(try_create_symlink(&external_file, &file_link, false)?);

        let removed = sweep_stale_incoming(&paths, Duration::ZERO)?;
        assert_eq!(removed, 2, "both symlinks inside incoming/ should be unlinked");
        assert!(
            fs::symlink_metadata(&dir_link).is_err(),
            "directory symlink must be unlinked"
        );
        assert!(
            fs::symlink_metadata(&file_link).is_err(),
            "file symlink must be unlinked"
        );
        assert!(
            external_victim.exists(),
            "files inside symlinked external directory must NOT be deleted"
        );
        assert!(
            external_file.exists(),
            "target of symlinked external file must NOT be deleted"
        );
        Ok(())
    }

    #[test]
    fn install_batch_rejects_incoming_symlink_without_chmod_or_install() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = ArchivePaths::new(tmp.path().join("archive"));
        fs::create_dir_all(paths.objects_dir())?;
        fs::create_dir_all(paths.incoming_dir())?;

        let payload = b"external-secret-payload";
        let sha = sha256_bytes(payload);
        let external_target = tmp.path().join("secret.txt");
        fs::write(&external_target, payload)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&external_target, fs::Permissions::from_mode(0o640))?;
        }

        let inc_link = incoming_path(&paths, &sha)?;
        fs::create_dir_all(inc_link.parent().unwrap())?;
        if !try_create_symlink(&external_target, &inc_link, false)? {
            return Ok(());
        }

        let res = install_batch_from_incoming(&paths, std::slice::from_ref(&sha), &HashSet::new());
        assert!(
            res.is_err(),
            "incoming symlink must be rejected even when target matches SHA-256"
        );
        assert!(
            fs::symlink_metadata(&inc_link).is_err(),
            "rejected incoming symlink should be unlinked"
        );
        assert!(
            !object_path(&paths, &sha)?.exists(),
            "symlink must never be installed into objects/"
        );
        assert_eq!(fs::read(&external_target)?, payload);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&external_target)?.permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o640,
                "external symlink target permissions must remain untouched"
            );
        }
        Ok(())
    }
}
