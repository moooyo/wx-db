//! Stateless pure-Rust SQLCipher 4.x (macOS WeChat 4.1.7+ / 4.2.1) page decryption,
//! two-phase WAL patching, and APFS Copy-on-Write (`cp -c`) snapshotting.
#[cfg(target_os = "macos")]
use std::process::Command;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use aes::cipher::{block_padding::NoPadding, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use anyhow::{bail, ensure, Context, Result};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use sha2::Sha512;

type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;
type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type HmacSha512 = Hmac<Sha512>;

pub const PAGE_SIZE: usize = 4096;
pub const SALT_SIZE: usize = 16;
pub const IV_SIZE: usize = 16;
pub const HMAC_SIZE: usize = 64;
pub const RESERVE_SIZE: usize = IV_SIZE + HMAC_SIZE; // 80 bytes
pub const KDF_ITER: u32 = 256_000;
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
const WAL_HEADER_SIZE: usize = 32;
const WAL_FRAME_HEADER_SIZE: usize = 24;
const WAL_FRAME_SIZE: usize = WAL_FRAME_HEADER_SIZE + PAGE_SIZE;

const IN_MEMORY_DECRYPT_RETRIES: usize = 3;

/// Open a SQLCipher 4.x (or plaintext) `.db` + `-wal` pair strictly read-only via the
/// on-demand [`wx_sqlcipher_vfs`] `sqlite3_vfs` with **ZERO** temporary disk writes and **ZERO**
/// full-table RAM hydration (bounded ~1 MiB LRU page cache per connection).
///
/// Retries up to 3 times (50ms backoff) on transient concurrent WeChat WAL checkpoint tears.
pub fn open_decrypted_db_ro(
    db_path: &Path,
    raw_key: &[u8; 32],
    cache: &mut DerivedKeyCache,
) -> Result<rusqlite::Connection> {
    let mut last_err = None;
    for attempt in 0..IN_MEMORY_DECRYPT_RETRIES {
        match open_decrypted_db_ro_once(db_path, raw_key, cache) {
            Ok(conn) => return Ok(conn),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < IN_MEMORY_DECRYPT_RETRIES {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to open {}", db_path.display())))
}

/// Open a [`crate::wechat::wal_btree::WalDbReader`] with retry on transient concurrent WAL tears.
pub fn open_wal_reader_retry(
    db_path: &Path,
    raw_key: &[u8; 32],
    cache: &mut DerivedKeyCache,
    tracked_prefixes: Option<&[&str]>,
) -> Result<crate::wechat::wal_btree::WalDbReader> {
    let mut last_err = None;
    for attempt in 0..IN_MEMORY_DECRYPT_RETRIES {
        match crate::wechat::wal_btree::WalDbReader::open(db_path, raw_key, cache, tracked_prefixes)
        {
            Ok(r) => return Ok(r),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < IN_MEMORY_DECRYPT_RETRIES {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to open {}", db_path.display())))
}

type WalVfsScan = (File, HashMap<u32, u64>, Option<u32>);

fn scan_committed_wal_for_vfs(wal_path: &Path) -> Result<Option<WalVfsScan>> {
    use crate::wechat::wal_btree::wal_checksum;
    use std::io::BufReader;

    let Ok(mut wf) = File::open(wal_path) else {
        return Ok(None);
    };
    let len = wf.metadata()?.len() as usize;
    if len < WAL_HEADER_SIZE + WAL_FRAME_SIZE {
        return Ok(None);
    }
    let mut hdr = [0u8; WAL_HEADER_SIZE];
    if wf.read_exact(&mut hdr).is_err() {
        return Ok(None);
    }
    let magic = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
    let big_endian_cksum = match magic {
        0x377f_0682 => false,
        0x377f_0683 => true,
        _ => return Ok(None),
    };
    let hdr_cksum = wal_checksum(&hdr[..24], (0, 0), big_endian_cksum);
    let stored_hdr_cksum = (
        u32::from_be_bytes(hdr[24..28].try_into().unwrap()),
        u32::from_be_bytes(hdr[28..32].try_into().unwrap()),
    );
    if hdr_cksum != stored_hdr_cksum {
        bail!("WAL header checksum mismatch for {}", wal_path.display());
    }
    let salt1 = &hdr[16..20];
    let salt2 = &hdr[20..24];
    let total_frames = (len - WAL_HEADER_SIZE) / WAL_FRAME_SIZE;

    let mut running_cksum = hdr_cksum;
    let mut pending: Vec<(u32, u64)> = Vec::new();
    let mut committed: HashMap<u32, u64> = HashMap::new();
    let mut committed_db_pages: Option<u32> = None;
    let mut frame_buf = vec![0u8; WAL_FRAME_SIZE];
    {
        let mut buffered = BufReader::with_capacity(64 * 1024, &mut wf);
        for frame_idx in 0..total_frames {
            if buffered.read_exact(&mut frame_buf).is_err() {
                break;
            }
            if &frame_buf[8..12] != salt1 || &frame_buf[12..16] != salt2 {
                break;
            }
            let pgno = u32::from_be_bytes(frame_buf[0..4].try_into().unwrap());
            let commit_size = u32::from_be_bytes(frame_buf[4..8].try_into().unwrap());
            let stored_s0 = u32::from_be_bytes(frame_buf[16..20].try_into().unwrap());
            let stored_s1 = u32::from_be_bytes(frame_buf[20..24].try_into().unwrap());
            let c1 = wal_checksum(&frame_buf[0..8], running_cksum, big_endian_cksum);
            let c2 = wal_checksum(
                &frame_buf[WAL_FRAME_HEADER_SIZE..WAL_FRAME_SIZE],
                c1,
                big_endian_cksum,
            );
            if c2 != (stored_s0, stored_s1) {
                break;
            }
            running_cksum = c2;
            if pgno > 0 {
                let page_off =
                    (WAL_HEADER_SIZE + frame_idx * WAL_FRAME_SIZE + WAL_FRAME_HEADER_SIZE) as u64;
                pending.push((pgno - 1, page_off));
            }
            if commit_size > 0 {
                committed_db_pages = Some(commit_size);
                for (p0, off) in pending.drain(..) {
                    committed.insert(p0, off);
                }
            }
        }
    }
    if committed.is_empty() {
        return Ok(None);
    }
    Ok(Some((wf, committed, committed_db_pages)))
}

fn open_decrypted_db_ro_once(
    db_path: &Path,
    raw_key: &[u8; 32],
    cache: &mut DerivedKeyCache,
) -> Result<rusqlite::Connection> {
    let mut db_file = File::open(db_path)
        .with_context(|| format!("failed to open {}", db_path.display()))?;
    let file_len = db_file.metadata()?.len() as usize;
    ensure!(
        file_len >= PAGE_SIZE && file_len.is_multiple_of(PAGE_SIZE),
        "unexpected database length {file_len} for {}",
        db_path.display()
    );
    let main_pages = (file_len / PAGE_SIZE) as u32;

    let mut page0 = [0u8; PAGE_SIZE];
    db_file
        .read_exact(&mut page0)
        .with_context(|| format!("failed to read page 0 of {}", db_path.display()))?;

    let (decrypt_fn, plain0): (Option<wx_sqlcipher_vfs::PageDecryptFn>, [u8; PAGE_SIZE]) =
        if &page0[..16] == SQLITE_HEADER {
            (None, page0)
        } else {
            let salt: [u8; SALT_SIZE] = page0[..SALT_SIZE].try_into().expect("16B salt");
            let (enc_key, mac_key) = cache.get_or_derive(raw_key, &salt);
            let dec0 = decrypt_page(&enc_key, &mac_key, 0, &page0)
                .with_context(|| format!("failed to decrypt page 0 of {}", db_path.display()))?;
            ensure!(
                &dec0[..16] == SQLITE_HEADER,
                "decrypted page 0 of {} is not a valid SQLite header",
                db_path.display()
            );
            let f: wx_sqlcipher_vfs::PageDecryptFn =
                Box::new(move |pgno, raw| decrypt_page(&enc_key, &mac_key, pgno, raw));
            (Some(f), dec0)
        };

    let raw_ps = u16::from_be_bytes([plain0[16], plain0[17]]);
    let page_size = if raw_ps == 1 { 65536 } else { raw_ps as usize };
    ensure!(
        page_size == PAGE_SIZE,
        "unsupported SQLite page_size={page_size} in {} (expected {PAGE_SIZE})",
        db_path.display()
    );

    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let (wal_file, wal_offsets, wal_db_pages) = match scan_committed_wal_for_vfs(&wal_path)? {
        Some((wf, map, sz)) => (Some(wf), map, sz),
        None => (None, HashMap::new(), None),
    };
    let mut total_pages = wal_db_pages.unwrap_or(main_pages).max(1);
    if let Some(&max_pg) = wal_offsets.keys().max() {
        total_pages = total_pages.max(max_pg.saturating_add(1));
    }

    let conn = wx_sqlcipher_vfs::open_readonly_with_wal(
        db_file,
        wal_file,
        wal_offsets,
        total_pages,
        decrypt_fn,
    )?;
    // Touch sqlite_master immediately so any concurrent WeChat checkpoint tear surfaces inside
    // `open_decrypted_db_ro`'s retry loop.
    let _: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
        .with_context(|| format!("sqlite_master verification failed for {}", db_path.display()))?;
    Ok(conn)
}

/// Cache of derived `(enc_key, mac_key)` pairs keyed by 16-byte per-DB salt.
#[derive(Debug, Default, Clone)]
pub struct DerivedKeyCache {
    by_salt: HashMap<[u8; SALT_SIZE], ([u8; 32], [u8; 32])>,
}

impl DerivedKeyCache {
    pub fn merge_from(&mut self, other: DerivedKeyCache) {
        for (salt, keys) in other.by_salt {
            self.by_salt.entry(salt).or_insert(keys);
        }
    }

    pub fn get_or_derive(
        &mut self,
        raw_key: &[u8; 32],
        salt: &[u8; SALT_SIZE],
    ) -> ([u8; 32], [u8; 32]) {
        *self.by_salt.entry(*salt).or_insert_with(|| {
            let mut enc_key = [0u8; 32];
            pbkdf2_hmac::<Sha512>(raw_key, salt, KDF_ITER, &mut enc_key);

            let mut mac_salt = [0u8; SALT_SIZE];
            for (i, b) in salt.iter().enumerate() {
                mac_salt[i] = b ^ 0x3a;
            }
            let mut mac_key = [0u8; 32];
            pbkdf2_hmac::<Sha512>(&enc_key, &mac_salt, 2, &mut mac_key);
            (enc_key, mac_key)
        })
    }
}

/// Snapshot a file with APFS `cp -c` (CoW `clonefile`) on macOS, falling back to regular copy.
pub fn clone_snapshot_file(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(status) = Command::new("cp").arg("-c").arg(src).arg(dst).status() {
            if status.success() {
                return Ok(());
            }
        }
    }
    fs::copy(src, dst)
        .with_context(|| format!("failed to copy {} -> {}", src.display(), dst.display()))?;
    Ok(())
}

/// SQLite reserves the 4096-byte page at byte offset `0x4000_0000` (1 GiB, 0-based page 262144)
/// as the unencrypted `PENDING_BYTE` lock-byte page; SQLCipher leaves it all-zero without HMAC.
const SQLITE_LOCK_BYTE_PAGE: u32 = (0x4000_0000 / PAGE_SIZE) as u32;

/// Verify HMAC-SHA512 and decrypt one 4096-byte SQLCipher 4.x page (0-based `page_num`).
pub fn decrypt_page(
    enc_key: &[u8; 32],
    mac_key: &[u8; 32],
    page_num: u32,
    page: &[u8; PAGE_SIZE],
) -> Result<[u8; PAGE_SIZE]> {
    if page_num == SQLITE_LOCK_BYTE_PAGE && page.iter().all(|&b| b == 0) {
        return Ok([0u8; PAGE_SIZE]);
    }
    let offset = if page_num == 0 { SALT_SIZE } else { 0 };
    let cipher_end = PAGE_SIZE - RESERVE_SIZE;
    let iv_end = cipher_end + IV_SIZE;

    let mut mac = HmacSha512::new_from_slice(mac_key).expect("HMAC accepts any key size");
    mac.update(&page[offset..iv_end]);
    mac.update(&(page_num + 1).to_le_bytes());
    let expected_mac = &page[iv_end..PAGE_SIZE];
    mac.verify_slice(expected_mac)
        .map_err(|_| anyhow::anyhow!("HMAC-SHA512 verification failed on page {page_num}"))?;

    let iv = &page[cipher_end..iv_end];
    let mut out = *page;
    let cipher_slice = &mut out[offset..cipher_end];
    Aes256CbcDec::new_from_slices(enc_key, iv)
        .expect("32B key and 16B iv")
        .decrypt_padded_mut::<NoPadding>(cipher_slice)
        .map_err(|_| anyhow::anyhow!("AES-256-CBC decryption failed on page {page_num}"))?;

    if page_num == 0 {
        out[..16].copy_from_slice(SQLITE_HEADER);
    }
    Ok(out)
}

/// Create a fresh 4096-byte-page SQLite database configured with an 80-byte per-page reserve
/// (matching SQLCipher 4.x's on-disk page layout) for realistic encryption tests.
pub fn create_reserved_sqlite_db(path: &Path) -> Result<rusqlite::Connection> {
    {
        let c = rusqlite::Connection::open(path)?;
        c.execute_batch("PRAGMA page_size = 4096; CREATE TABLE _r(x); DROP TABLE _r; VACUUM;")?;
    }
    let mut bytes = fs::read(path)?;
    ensure!(bytes.len() == PAGE_SIZE, "expected 1-page empty sqlite db");
    bytes[20] = RESERVE_SIZE as u8;
    let usable = (PAGE_SIZE - RESERVE_SIZE) as u16;
    bytes[105..107].copy_from_slice(&usable.to_be_bytes());
    fs::write(path, &bytes)?;
    Ok(rusqlite::Connection::open(path)?)
}

/// Encrypt one 4096-byte plaintext SQLite page into SQLCipher 4.x format (used in tests & fixtures).
pub fn encrypt_page(
    enc_key: &[u8; 32],
    mac_key: &[u8; 32],
    salt: &[u8; SALT_SIZE],
    iv: &[u8; IV_SIZE],
    page_num: u32,
    plain_page: &[u8; PAGE_SIZE],
) -> Result<[u8; PAGE_SIZE]> {
    let offset = if page_num == 0 { SALT_SIZE } else { 0 };
    let cipher_end = PAGE_SIZE - RESERVE_SIZE;
    let iv_end = cipher_end + IV_SIZE;

    let mut out = *plain_page;
    if page_num == 0 {
        out[..SALT_SIZE].copy_from_slice(salt);
    }
    let slice = &mut out[offset..cipher_end];
    let len = slice.len();
    Aes256CbcEnc::new_from_slices(enc_key, iv)
        .expect("32B key and 16B iv")
        .encrypt_padded_mut::<NoPadding>(slice, len)
        .map_err(|_| anyhow::anyhow!("AES-256-CBC encryption failed on page {page_num}"))?;

    out[cipher_end..iv_end].copy_from_slice(iv);
    let mut mac = HmacSha512::new_from_slice(mac_key).expect("HMAC accepts any key size");
    mac.update(&out[offset..iv_end]);
    mac.update(&(page_num + 1).to_le_bytes());
    let tag = mac.finalize().into_bytes();
    out[iv_end..PAGE_SIZE].copy_from_slice(&tag);
    Ok(out)
}

/// Clone `db_path` (and its sibling `-wal` if present) into `temp_dir`, decrypt all pages,
/// apply committed WAL frames via two-phase patching, and return the plaintext `.db` path.
///
/// If `db_path` is already plaintext SQLite (e.g. in local tests), returns the cloned copy directly.
pub fn decrypt_db_with_wal(
    db_path: &Path,
    raw_key: &[u8; 32],
    cache: &mut DerivedKeyCache,
    temp_dir: &Path,
) -> Result<PathBuf> {
    let file_name = db_path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("invalid db path {}", db_path.display()))?;
    let snap_db = temp_dir.join(format!("snap-{}", file_name.to_string_lossy()));
    let out_db = temp_dir.join(format!("plain-{}", file_name.to_string_lossy()));
    clone_snapshot_file(db_path, &snap_db)?;

    let wal_src = PathBuf::from(format!("{}-wal", db_path.display()));
    let snap_wal = if wal_src.exists() {
        let p = temp_dir.join(format!("snap-{}-wal", file_name.to_string_lossy()));
        clone_snapshot_file(&wal_src, &p)?;
        Some(p)
    } else {
        None
    };

    let mut reader = File::open(&snap_db)?;
    let file_len = reader.metadata()?.len() as usize;
    ensure!(
        file_len >= PAGE_SIZE && file_len.is_multiple_of(PAGE_SIZE),
        "unexpected database length {file_len} for {}",
        db_path.display()
    );

    let mut page0 = [0u8; PAGE_SIZE];
    reader.read_exact(&mut page0)?;
    if &page0[..16] == SQLITE_HEADER {
        // Already plaintext SQLite (useful for synthetic fixtures); copy sibling WAL if any.
        fs::rename(&snap_db, &out_db)?;
        if let Some(sw) = snap_wal {
            let _ = fs::rename(sw, PathBuf::from(format!("{}-wal", out_db.display())));
        }
        return Ok(out_db);
    }

    let salt: [u8; SALT_SIZE] = page0[..SALT_SIZE].try_into().expect("16B salt");
    let (enc_key, mac_key) = cache.get_or_derive(raw_key, &salt);

    let num_pages = file_len / PAGE_SIZE;
    let mut writer = File::create(&out_db)?;
    let dec0 = decrypt_page(&enc_key, &mac_key, 0, &page0)?;
    writer.write_all(&dec0)?;

    let mut buf = [0u8; PAGE_SIZE];
    for pno in 1..num_pages {
        reader.read_exact(&mut buf)?;
        let dec = decrypt_page(&enc_key, &mac_key, pno as u32, &buf)?;
        writer.write_all(&dec)?;
    }

    // Two-phase WAL patching: only apply frames up to the last committed transaction.
    if let Some(wal_path) = snap_wal {
        patch_wal(&wal_path, &mut writer, &enc_key, &mac_key)?;
        let _ = fs::remove_file(wal_path);
    }
    writer.flush()?;
    let _ = fs::remove_file(snap_db);

    Ok(out_db)
}

fn patch_wal(
    wal_path: &Path,
    out_db: &mut File,
    enc_key: &[u8; 32],
    mac_key: &[u8; 32],
) -> Result<usize> {
    let wal_bytes = fs::read(wal_path)?;
    if wal_bytes.len() < WAL_HEADER_SIZE + WAL_FRAME_SIZE {
        return Ok(0);
    }
    let magic = u32::from_be_bytes(wal_bytes[0..4].try_into().unwrap());
    if magic != 0x377f_0682 && magic != 0x377f_0683 {
        bail!("invalid WAL header magic 0x{magic:08x}");
    }
    let header_salt1 = &wal_bytes[16..20];
    let header_salt2 = &wal_bytes[20..24];

    let total_frames = (wal_bytes.len() - WAL_HEADER_SIZE) / WAL_FRAME_SIZE;

    // Phase 1: locate the last valid frame with matching salts and commit_size > 0.
    let mut last_commit: Option<usize> = None;
    for idx in 0..total_frames {
        let base = WAL_HEADER_SIZE + idx * WAL_FRAME_SIZE;
        let frame_salt1 = &wal_bytes[base + 8..base + 12];
        let frame_salt2 = &wal_bytes[base + 12..base + 16];
        if frame_salt1 != header_salt1 || frame_salt2 != header_salt2 {
            break;
        }
        let commit_size = u32::from_be_bytes(wal_bytes[base + 4..base + 8].try_into().unwrap());
        if commit_size > 0 {
            last_commit = Some(idx);
        }
    }

    let Some(end_idx) = last_commit else {
        return Ok(0);
    };

    // Phase 2: decrypt frames 0..=end_idx and patch target pages into out_db.
    let mut patched = 0usize;
    for idx in 0..=end_idx {
        let base = WAL_HEADER_SIZE + idx * WAL_FRAME_SIZE;
        let pgno_1based = u32::from_be_bytes(wal_bytes[base..base + 4].try_into().unwrap());
        if pgno_1based == 0 {
            continue;
        }
        let page_num = pgno_1based - 1;
        let enc_page: &[u8; PAGE_SIZE] = wal_bytes
            [base + WAL_FRAME_HEADER_SIZE..base + WAL_FRAME_SIZE]
            .try_into()
            .unwrap();
        let dec = decrypt_page(enc_key, mac_key, page_num, enc_page)?;
        out_db.seek(SeekFrom::Start((page_num as u64) * (PAGE_SIZE as u64)))?;
        out_db.write_all(&dec)?;
        patched += 1;
    }
    Ok(patched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn roundtrip_sqlcipher4_db_and_two_phase_wal_patch() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let plain_path = tmp.path().join("orig.db");
        {
            let conn = create_reserved_sqlite_db(&plain_path)?;
            conn.execute_batch(
                "CREATE TABLE items(id INTEGER PRIMARY KEY, val TEXT);
                 INSERT INTO items VALUES (1, 'before_wal');",
            )?;
        }

        // Create a second copy with an updated row so we have a valid updated page to put in WAL.
        let updated_path = tmp.path().join("updated.db");
        fs::copy(&plain_path, &updated_path)?;
        {
            let conn = Connection::open(&updated_path)?;
            conn.execute("UPDATE items SET val = 'after_wal_commit' WHERE id = 1", [])?;
        }

        let raw_key = [0x42u8; 32];
        let salt = [0x11u8; 16];
        let iv = [0x22u8; 16];
        let mut cache = DerivedKeyCache::default();
        let (enc_key, mac_key) = cache.get_or_derive(&raw_key, &salt);

        // Encrypt original DB into `enc.db`.
        let orig_bytes = fs::read(&plain_path)?;
        let upd_bytes = fs::read(&updated_path)?;
        let enc_db_path = tmp.path().join("enc.db");
        let mut enc_out = Vec::with_capacity(orig_bytes.len());
        for (pno, arr) in orig_bytes.as_chunks::<PAGE_SIZE>().0.iter().enumerate() {
            let enc = encrypt_page(&enc_key, &mac_key, &salt, &iv, pno as u32, arr)?;
            enc_out.extend_from_slice(&enc);
        }
        fs::write(&enc_db_path, &enc_out)?;

        // Construct an encrypted WAL containing all changed pages + one uncommitted trailing frame.
        let mut wal = vec![0u8; WAL_HEADER_SIZE];
        wal[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
        wal[16..20].copy_from_slice(&[1, 2, 3, 4]);
        wal[20..24].copy_from_slice(&[5, 6, 7, 8]);
        let changed: Vec<(usize, &[u8; PAGE_SIZE])> = upd_bytes
            .as_chunks::<PAGE_SIZE>()
            .0
            .iter()
            .enumerate()
            .filter(|(i, ch)| &orig_bytes[i * PAGE_SIZE..(i + 1) * PAGE_SIZE] != ch.as_slice())
            .collect();
        for (idx, (pno, ch)) in changed.iter().enumerate() {
            let is_last = idx + 1 == changed.len();
            let mut fhdr = [0u8; WAL_FRAME_HEADER_SIZE];
            fhdr[0..4].copy_from_slice(&((*pno as u32) + 1).to_be_bytes());
            if is_last {
                fhdr[4..8].copy_from_slice(&((upd_bytes.len() / PAGE_SIZE) as u32).to_be_bytes());
            }
            fhdr[8..12].copy_from_slice(&[1, 2, 3, 4]);
            fhdr[12..16].copy_from_slice(&[5, 6, 7, 8]);
            wal.extend_from_slice(&fhdr);
            let enc = encrypt_page(&enc_key, &mac_key, &salt, &iv, *pno as u32, ch)?;
            wal.extend_from_slice(&enc);
        }
        // Append an uncommitted partial transaction frame (commit_size = 0) with bogus data:
        // Phase 1 must exclude it!
        let mut uncomm_hdr = [0u8; WAL_FRAME_HEADER_SIZE];
        uncomm_hdr[0..4].copy_from_slice(&2u32.to_be_bytes());
        uncomm_hdr[8..12].copy_from_slice(&[1, 2, 3, 4]);
        uncomm_hdr[12..16].copy_from_slice(&[5, 6, 7, 8]);
        wal.extend_from_slice(&uncomm_hdr);
        wal.extend_from_slice(&[0xFFu8; PAGE_SIZE]);

        fs::write(format!("{}-wal", enc_db_path.display()), &wal)?;

        let work = tempfile::tempdir()?;
        let dec_path = decrypt_db_with_wal(&enc_db_path, &raw_key, &mut cache, work.path())?;
        let conn = Connection::open(&dec_path)?;
        let val: String = conn.query_row("SELECT val FROM items WHERE id = 1", [], |r| r.get(0))?;
        assert_eq!(val, "after_wal_commit");
        Ok(())
    }

    #[test]
    fn open_decrypted_db_ro_hydrates_wal_db_in_memory_without_temp_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("wal_mem.db");
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = WAL;
             CREATE TABLE kv(k TEXT, v BLOB);
             INSERT INTO kv(rowid, k, v) VALUES (7, 'a', X'DEADBEEF');
             PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO kv(rowid, k, v) VALUES (42, 'wal_live', X'CAFE');",
        )?;
        let mut cache = DerivedKeyCache::default();
        let mem = open_decrypted_db_ro(&db_path, &[0u8; 32], &mut cache)?;
        let (rid, k, v): (i64, String, Vec<u8>) =
            mem.query_row("SELECT rowid, k, v FROM kv WHERE rowid = 42", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        assert_eq!(rid, 42);
        assert_eq!(k, "wal_live");
        assert_eq!(v, vec![0xCA, 0xFE]);
        Ok(())
    }

    #[test]
    fn allows_all_zero_sqlite_lock_byte_page_at_1gib() {
        let enc_key = [0x11u8; 32];
        let mac_key = [0x22u8; 32];
        let zero_page = [0u8; PAGE_SIZE];
        let out = decrypt_page(&enc_key, &mac_key, SQLITE_LOCK_BYTE_PAGE, &zero_page).unwrap();
        assert_eq!(out, zero_page);
        // Non-zero lock-byte page or zero page at another index must still fail HMAC verification.
        assert!(decrypt_page(&enc_key, &mac_key, 1, &zero_page).is_err());
    }
}
