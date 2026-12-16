//! Content-addressed immutable original files under `objects/<xx>/<sha256>`.
use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::db::{now_ms, ArchiveDb, ArchivePaths};

/// Validate a 64-character lowercase hexadecimal SHA-256 digest.
pub fn validate_sha256(hash: &str) -> Result<()> {
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "invalid SHA-256 digest: {hash:?}"
    );
    Ok(())
}

/// Compute lowercase hex SHA-256 of an in-memory byte slice.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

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
    let dst = object_path(paths, &hash)?;
    if dst.exists() {
        return Ok((hash, bytes.len() as u64, None));
    }
    let parent = dst.parent().expect("shard dir");
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(&dst) {
        Ok(_) => Ok((hash.clone(), bytes.len() as u64, Some(hash[..2].to_string()))),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
            Ok((hash, bytes.len() as u64, None))
        }
        Err(e) => Err(e.error.into()),
    }
}

/// Sync each unique touched object shard directory once after a batch of [`put_bytes_deferred_dir_sync`].
pub fn sync_shard_dirs(paths: &ArchivePaths, shards: &std::collections::HashSet<String>) -> Result<()> {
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

/// Verify an uploaded file in `incoming/<xx>/<sha256>` and atomically move it into `objects/`.
///
/// Returns `Ok(Some(bytes))` if the blob is present in `objects/` (already existed or newly
/// verified & moved), or `Ok(None)` if not present in either `objects/` or `incoming/`.
/// Returns an error if the incoming file exists but fails SHA-256 verification (the corrupt
/// incoming file is left out of `objects/`).
pub fn install_from_incoming(paths: &ArchivePaths, sha256: &str) -> Result<Option<u64>> {
    validate_sha256(sha256)?;
    let dst = object_path(paths, sha256)?;
    let src = incoming_path(paths, sha256)?;

    if dst.exists() {
        let meta = fs::metadata(&dst)?;
        let _ = fs::remove_file(&src);
        return Ok(Some(meta.len()));
    }
    if !src.exists() {
        return Ok(None);
    }

    let (actual, len) = sha256_file(&src)?;
    if actual != sha256 {
        bail!(
            "incoming blob {} failed SHA-256 check (got {})",
            sha256,
            actual
        );
    }
    let parent = dst.parent().expect("shard dir");
    fs::create_dir_all(parent)?;
    File::open(&src)?.sync_all()?;
    fs::rename(&src, &dst)
        .with_context(|| format!("failed to install {} into objects/", sha256))?;
    sync_dir(parent)?;
    Ok(Some(len))
}

/// Parallel batch version of `install_from_incoming`: verifies SHA-256 and atomically renames
/// files from `incoming/` into `objects/` across CPU cores, then calls `sync_dir` once per
/// touched 256-way shard directory instead of issuing two serial `fsync` barriers per blob.
pub fn install_batch_from_incoming(
    paths: &ArchivePaths,
    shas: &[String],
) -> Result<HashMap<String, u64>> {
    if shas.is_empty() {
        return Ok(HashMap::new());
    }
    let mut shards_needed: BTreeSet<&str> = BTreeSet::new();
    for s in shas {
        validate_sha256(s)?;
        shards_needed.insert(&s[..2]);
    }
    for shard in &shards_needed {
        fs::create_dir_all(paths.objects_dir().join(shard))?;
    }

    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 12)
        .min(shas.len());
    let chunk_size = shas.len().div_ceil(workers);

    let mut installed = HashMap::with_capacity(shas.len());
    let mut touched_shards: BTreeSet<String> = BTreeSet::new();

    type WorkerBatchResult = Result<(Vec<(String, u64)>, BTreeSet<String>)>;

    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::with_capacity(workers);
        for chunk in shas.chunks(chunk_size) {
            handles.push(scope.spawn(move || -> WorkerBatchResult {
                let mut local_installed = Vec::with_capacity(chunk.len());
                let mut local_shards = BTreeSet::new();
                for sha in chunk {
                    let dst = object_path(paths, sha)?;
                    let src = incoming_path(paths, sha)?;
                    if dst.exists() {
                        let meta = fs::metadata(&dst)?;
                        let _ = fs::remove_file(&src);
                        local_installed.push((sha.clone(), meta.len()));
                        continue;
                    }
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
                    File::open(&src)?.sync_all()?;
                    fs::rename(&src, &dst)
                        .with_context(|| format!("failed to install {} into objects/", sha))?;
                    local_shards.insert(sha[..2].to_string());
                    local_installed.push((sha.clone(), len));
                }
                Ok((local_installed, local_shards))
            }));
        }

        for h in handles {
            let (local_inst, local_sh) = h
                .join()
                .map_err(|_| anyhow::anyhow!("blob install worker thread panicked"))??;
            for (k, v) in local_inst {
                installed.insert(k, v);
            }
            touched_shards.extend(local_sh);
        }
        Ok(())
    })?;

    // Sync each touched shard directory once (<= 256 dirs total) in parallel.
    let shard_list: Vec<String> = touched_shards.into_iter().collect();
    if !shard_list.is_empty() {
        let sw = workers.min(shard_list.len());
        let sc = shard_list.len().div_ceil(sw);
        std::thread::scope(|scope| -> Result<()> {
            let mut handles = Vec::with_capacity(sw);
            for chunk in shard_list.chunks(sc) {
                handles.push(scope.spawn(move || -> Result<()> {
                    for sh in chunk {
                        sync_dir(&paths.objects_dir().join(sh))?;
                    }
                    Ok(())
                }));
            }
            for h in handles {
                h.join()
                    .map_err(|_| anyhow::anyhow!("shard sync worker panicked"))??;
            }
            Ok(())
        })?;
    }

    Ok(installed)
}

/// Delete a file from `incoming/` if present (e.g. for blocklisted/purged hashes).
pub fn remove_incoming(paths: &ArchivePaths, sha256: &str) {
    if let Ok(p) = incoming_path(paths, sha256) {
        let _ = fs::remove_file(p);
    }
}

/// Delete a blob and any cached derivatives from disk.
pub fn remove_object_and_derivatives(paths: &ArchivePaths, sha256: &str) -> Result<()> {
    let dst = object_path(paths, sha256)?;
    if dst.exists() {
        fs::remove_file(&dst)?;
    }
    let deriv_shard = paths.derivatives_dir().join(&sha256[..2]);
    if deriv_shard.is_dir() {
        for ext in ["ogg", "webp", "jpg", "mp4"] {
            let candidate = deriv_shard.join(format!("{sha256}.{ext}"));
            if candidate.exists() {
                let _ = fs::remove_file(candidate);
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

/// Walk all `present` blobs in `archive.db`, verify SHA-256 on disk, and persist corrupt/missing
/// hashes into `local_state.json`.
pub fn verify_all(db: &ArchiveDb) -> Result<VerifyReport> {
    let blobs = db.list_present_blobs()?;
    let mut ok = 0usize;
    let mut missing = Vec::new();
    let mut corrupt = Vec::new();
    let mut bad_set = BTreeSet::new();

    for (sha256, expected_len) in &blobs {
        let p = object_path(db.paths(), sha256)?;
        if !p.exists() {
            missing.push(sha256.clone());
            bad_set.insert(sha256.clone());
            continue;
        }
        match sha256_file(&p) {
            Ok((actual, len)) if actual == *sha256 && len == *expected_len => {
                ok += 1;
            }
            _ => {
                corrupt.push(sha256.clone());
                bad_set.insert(sha256.clone());
            }
        }
    }

    let mut state = db.load_local_state()?;
    state.last_verify_ms = Some(now_ms());
    state.corrupt_blobs = bad_set;
    db.save_local_state(&state)?;

    Ok(VerifyReport {
        checked: blobs.len(),
        ok,
        missing,
        corrupt,
    })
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
}
