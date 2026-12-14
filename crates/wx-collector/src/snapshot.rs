#[cfg(target_os = "macos")]
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use tempfile::TempDir;

use crate::crypto::{decrypt_db_to_file, patch_wal_to_decrypted_db, CryptoParams, SaltKeyCache};
use crate::error::CollectorError;

/// RAII handle to a decrypted, read-only SQLite snapshot created from a live WeChat DB.
///
/// The temporary directory (cloned encrypted triple + decrypted file) is automatically
/// cleaned up when this handle is dropped.
pub struct DecryptedSnapshot {
    _tempdir: TempDir,
    pub decrypted_path: PathBuf,
    pub wal_frames_patched: usize,
}

impl DecryptedSnapshot {
    /// Open the decrypted snapshot as a strict read-only standard SQLite connection.
    pub fn open_readonly(&self) -> Result<Connection, CollectorError> {
        let conn = Connection::open_with_flags(
            &self.decrypted_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Ok(conn)
    }
}

/// Clone a live WeChat database triple (`-wal` -> `.db` -> `-shm`) without locking the
/// running WeChat process (using APFS `clonefile(2)` on macOS), decrypt it in pure Rust,
/// apply committed WAL frames, and verify SQLite page integrity.
pub fn clone_and_decrypt_db(
    source_db: &Path,
    raw_key: &[u8; 32],
    cache: &SaltKeyCache,
    params: &CryptoParams,
) -> Result<DecryptedSnapshot, CollectorError> {
    let mut last_err = None;

    // Retry briefly if WeChat was mid-checkpoint during the clone triple.
    for attempt in 0..3 {
        match clone_and_decrypt_once(source_db, raw_key, cache, params) {
            Ok(snap) => return Ok(snap),
            Err(err @ CollectorError::HmacMismatch { .. }) if attempt == 0 => {
                // Wrong key will fail immediately on attempt 0; no point retrying wrong key on page 0.
                return Err(err);
            }
            Err(err) => {
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(30 * (attempt as u64 + 1)));
            }
        }
    }

    Err(last_err.unwrap_or_else(|| CollectorError::Snapshot("snapshot retries exhausted".into())))
}

fn clone_and_decrypt_once(
    source_db: &Path,
    raw_key: &[u8; 32],
    cache: &SaltKeyCache,
    params: &CryptoParams,
) -> Result<DecryptedSnapshot, CollectorError> {
    let tempdir = tempfile::tempdir()?;
    let db_name = source_db
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CollectorError::Snapshot("invalid source db path".into()))?;

    let src_wal = source_db.with_file_name(format!("{db_name}-wal"));
    let src_shm = source_db.with_file_name(format!("{db_name}-shm"));

    let dst_wal = tempdir.path().join(format!("{db_name}-wal"));
    let dst_db = tempdir.path().join(db_name);
    let dst_shm = tempdir.path().join(format!("{db_name}-shm"));

    // Clone order: -wal first, then .db, then -shm.
    if src_wal.is_file() {
        clone_or_copy(&src_wal, &dst_wal)?;
    }
    clone_or_copy(source_db, &dst_db)?;
    if src_shm.is_file() {
        let _ = clone_or_copy(&src_shm, &dst_shm);
    }

    let decrypted_path = tempdir.path().join(format!("{db_name}.decrypted.sqlite"));
    let wal_frames_patched = match decrypt_db_to_file(&dst_db, &decrypted_path, raw_key, cache, params)
    {
        Ok(salt) => {
            patch_wal_to_decrypted_db(&dst_wal, &decrypted_path, &salt, raw_key, cache, params)?
        }
        Err(CollectorError::AlreadyDecrypted) => {
            fs::copy(&dst_db, &decrypted_path)?;
            0
        }
        Err(e) => return Err(e),
    };

    // Quick sanity check that the resulting plaintext SQLite is structurally sound.
    let conn = Connection::open_with_flags(&decrypted_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let check: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if !check.eq_ignore_ascii_case("ok") {
        return Err(CollectorError::Snapshot(format!(
            "quick_check failed after WAL patch: {check}"
        )));
    }

    Ok(DecryptedSnapshot {
        _tempdir: tempdir,
        decrypted_path,
        wal_frames_patched,
    })
}

/// Zero-copy APFS `clonefile(2)` on macOS (same volume), with safe `fs::copy` fallback
/// when crossing filesystems or running on Linux.
pub fn clone_or_copy(src: &Path, dst: &Path) -> Result<(), CollectorError> {
    #[cfg(target_os = "macos")]
    {
        if try_apfs_clonefile(src, dst) {
            return Ok(());
        }
    }
    fs::copy(src, dst)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn try_apfs_clonefile(src: &Path, dst: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
    }

    let Ok(c_src) = CString::new(src.as_os_str().as_bytes()) else {
        return false;
    };
    let Ok(c_dst) = CString::new(dst.as_os_str().as_bytes()) else {
        return false;
    };

    // SAFETY: both pointers are valid NUL-terminated C strings.
    let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
    rc == 0
}
