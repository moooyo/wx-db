//! Stateless pure-Rust SQLCipher 4.x (macOS WeChat 4.1.7+ / 4.2.1) page decryption and
//! zero-temp-file read-only VFS opening with committed WAL overlay.
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use aes::cipher::{block_padding::NoPadding, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use sha2::Sha512;
use wx_sqlcipher_vfs::{
    parse_sqlite_page_size, scan_committed_wal, SQLITE_HEADER,
};

type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;
type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type HmacSha512 = Hmac<Sha512>;

pub const PAGE_SIZE: usize = wx_sqlcipher_vfs::PAGE_SIZE;
pub const SALT_SIZE: usize = 16;
pub const IV_SIZE: usize = 16;
pub const HMAC_SIZE: usize = 64;
pub const RESERVE_SIZE: usize = IV_SIZE + HMAC_SIZE; // 80 bytes
pub const KDF_ITER: u32 = 256_000;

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

fn open_decrypted_db_ro_once(
    db_path: &Path,
    raw_key: &[u8; 32],
    cache: &mut DerivedKeyCache,
) -> Result<rusqlite::Connection> {
    let mut db_file = File::open(db_path)
        .with_context(|| format!("failed to open {}", db_path.display()))?;
    let file_len = db_file.metadata()?.len() as usize;
    ensure!(
        file_len >= 18,
        "unexpected database length {file_len} for {}",
        db_path.display()
    );

    let mut hdr = [0u8; 18];
    db_file
        .read_exact(&mut hdr)
        .with_context(|| format!("failed to read header of {}", db_path.display()))?;

    let (decrypt_fn, page_size): (Option<wx_sqlcipher_vfs::PageDecryptFn>, usize) =
        if &hdr[..16] == SQLITE_HEADER {
            let ps = parse_sqlite_page_size(&hdr).ok_or_else(|| {
                anyhow::anyhow!("invalid SQLite page_size header in {}", db_path.display())
            })?;
            (None, ps)
        } else {
            ensure!(
                file_len >= PAGE_SIZE && file_len.is_multiple_of(PAGE_SIZE),
                "unexpected encrypted database length {file_len} for {}",
                db_path.display()
            );
            db_file.seek(SeekFrom::Start(0))?;
            let mut page0 = [0u8; PAGE_SIZE];
            db_file
                .read_exact(&mut page0)
                .with_context(|| format!("failed to read page 0 of {}", db_path.display()))?;
            let salt: [u8; SALT_SIZE] = page0[..SALT_SIZE].try_into().expect("16B salt");
            let (enc_key, mac_key) = cache.get_or_derive(raw_key, &salt);
            let dec0 = decrypt_page(&enc_key, &mac_key, 0, &page0)
                .with_context(|| format!("failed to decrypt page 0 of {}", db_path.display()))?;
            ensure!(
                &dec0[..16] == SQLITE_HEADER,
                "decrypted page 0 of {} is not a valid SQLite header",
                db_path.display()
            );
            let ps = parse_sqlite_page_size(&dec0).unwrap_or(0);
            ensure!(
                ps == PAGE_SIZE,
                "unsupported encrypted SQLite page_size={ps} in {} (expected {PAGE_SIZE})",
                db_path.display()
            );
            let f: wx_sqlcipher_vfs::PageDecryptFn = Box::new(move |pgno, raw| {
                let arr: &[u8; PAGE_SIZE] = raw
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("unexpected encrypted page size {}", raw.len()))?;
                Ok(decrypt_page(&enc_key, &mac_key, pgno, arr)?.to_vec())
            });
            (Some(f), PAGE_SIZE)
        };

    ensure!(
        file_len >= page_size && file_len.is_multiple_of(page_size),
        "unexpected database length {file_len} (page_size={page_size}) for {}",
        db_path.display()
    );
    let main_pages = (file_len / page_size) as u32;
    db_file.seek(SeekFrom::Start(0))?;

    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let (wal_file, wal_offsets, wal_db_pages) = if let Ok(mut wf) = File::open(&wal_path) {
        match scan_committed_wal(&mut wf, page_size)
            .with_context(|| format!("WAL scan failed for {}", wal_path.display()))?
        {
            Some(idx) if !idx.page_frames.is_empty() => {
                let offsets = idx.to_vfs_offsets(page_size);
                (Some(wf), offsets, idx.committed_db_pages)
            }
            _ => (None, HashMap::new(), None),
        }
    } else {
        (None, HashMap::new(), None)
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

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use wx_sqlcipher_vfs::{wal_checksum, WAL_FRAME_HEADER_SIZE, WAL_HEADER_SIZE, WAL_MAGIC_LE};

    #[test]
    fn roundtrip_sqlcipher4_db_and_wal_overlay_via_vfs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let plain_path = tmp.path().join("orig.db");
        {
            let conn = create_reserved_sqlite_db(&plain_path)?;
            conn.execute_batch(
                "CREATE TABLE items(id INTEGER PRIMARY KEY, val TEXT);
                 INSERT INTO items VALUES (1, 'before_wal');",
            )?;
        }

        // Create a second copy with an updated row so we have valid updated pages to put in WAL.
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

        // Construct an encrypted WAL with valid cumulative checksums + one uncommitted trailing frame.
        let mut wal = vec![0u8; WAL_HEADER_SIZE];
        wal[0..4].copy_from_slice(&WAL_MAGIC_LE.to_be_bytes());
        wal[8..12].copy_from_slice(&(PAGE_SIZE as u32).to_be_bytes());
        wal[16..20].copy_from_slice(&[1, 2, 3, 4]);
        wal[20..24].copy_from_slice(&[5, 6, 7, 8]);
        let (h0, h1) = wal_checksum(&wal[..24], (0, 0), false);
        wal[24..28].copy_from_slice(&h0.to_be_bytes());
        wal[28..32].copy_from_slice(&h1.to_be_bytes());

        let changed: Vec<(usize, &[u8; PAGE_SIZE])> = upd_bytes
            .as_chunks::<PAGE_SIZE>()
            .0
            .iter()
            .enumerate()
            .filter(|(i, ch)| &orig_bytes[i * PAGE_SIZE..(i + 1) * PAGE_SIZE] != ch.as_slice())
            .collect();
        let mut running = (h0, h1);
        for (idx, (pno, ch)) in changed.iter().enumerate() {
            let is_last = idx + 1 == changed.len();
            let mut fhdr = [0u8; WAL_FRAME_HEADER_SIZE];
            fhdr[0..4].copy_from_slice(&((*pno as u32) + 1).to_be_bytes());
            if is_last {
                fhdr[4..8].copy_from_slice(&((upd_bytes.len() / PAGE_SIZE) as u32).to_be_bytes());
            }
            fhdr[8..12].copy_from_slice(&[1, 2, 3, 4]);
            fhdr[12..16].copy_from_slice(&[5, 6, 7, 8]);
            let enc = encrypt_page(&enc_key, &mac_key, &salt, &iv, *pno as u32, ch)?;
            running = wal_checksum(&fhdr[0..8], running, false);
            running = wal_checksum(&enc, running, false);
            fhdr[16..20].copy_from_slice(&running.0.to_be_bytes());
            fhdr[20..24].copy_from_slice(&running.1.to_be_bytes());
            wal.extend_from_slice(&fhdr);
            wal.extend_from_slice(&enc);
        }
        // Append an uncommitted partial transaction frame (commit_size = 0) with bogus encrypted data:
        // VFS WAL scan must exclude it!
        let mut uncomm_hdr = [0u8; WAL_FRAME_HEADER_SIZE];
        uncomm_hdr[0..4].copy_from_slice(&2u32.to_be_bytes());
        uncomm_hdr[8..12].copy_from_slice(&[1, 2, 3, 4]);
        uncomm_hdr[12..16].copy_from_slice(&[5, 6, 7, 8]);
        let bogus_page = [0xFFu8; PAGE_SIZE];
        let u_cksum = wal_checksum(
            &bogus_page,
            wal_checksum(&uncomm_hdr[0..8], running, false),
            false,
        );
        uncomm_hdr[16..20].copy_from_slice(&u_cksum.0.to_be_bytes());
        uncomm_hdr[20..24].copy_from_slice(&u_cksum.1.to_be_bytes());
        wal.extend_from_slice(&uncomm_hdr);
        wal.extend_from_slice(&bogus_page);

        fs::write(format!("{}-wal", enc_db_path.display()), &wal)?;

        let conn = open_decrypted_db_ro(&enc_db_path, &raw_key, &mut cache)?;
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
