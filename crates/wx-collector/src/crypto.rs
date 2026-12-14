use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use aes::cipher::{block_padding::NoPadding, BlockDecryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use sha2::Sha512;

use crate::error::CollectorError;

type HmacSha512 = Hmac<Sha512>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
const WAL_HEADER_SIZE: usize = 32;
const WAL_FRAME_HEADER_SIZE: usize = 24;
const WAL_MAGIC_BE: u32 = 0x377f_0682;
const WAL_MAGIC_LE: u32 = 0x377f_0683;
const MAX_WAL_PAGE_NUMBER: u32 = 2_000_000;

/// SQLCipher / Apple SEE encryption parameters for WeChat databases.
#[derive(Debug, Clone, Copy)]
pub struct CryptoParams {
    pub page_size: usize,
    pub kdf_iter: u32,
    pub hmac_size: usize,
    pub reserve: usize,
    pub key_size: usize,
    pub salt_size: usize,
    pub iv_size: usize,
}

impl CryptoParams {
    /// Verified parameters for macOS WeChat 4.1.7+ / 4.2.1.
    pub const MACOS_4_X: Self = Self {
        page_size: 4096,
        kdf_iter: 256_000,
        hmac_size: 64, // HMAC-SHA512
        reserve: 80,   // IV(16) + HMAC(64)
        key_size: 32,
        salt_size: 16,
        iv_size: 16,
    };
}

/// In-memory cache of `salt -> (enc_key, mac_key)` so 256k-round PBKDF2 runs at most once per DB file.
#[derive(Clone, Default)]
pub struct SaltKeyCache {
    inner: Arc<Mutex<HashMap<[u8; 16], ([u8; 32], [u8; 32])>>>,
}

impl SaltKeyCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_or_derive(
        &self,
        raw_key: &[u8; 32],
        salt: &[u8; 16],
        params: &CryptoParams,
    ) -> ([u8; 32], [u8; 32]) {
        if let Some(pair) = self.inner.lock().unwrap().get(salt).copied() {
            return pair;
        }
        let enc_key = derive_enc_key(raw_key, salt, params);
        let mac_key = derive_mac_key(&enc_key, salt);
        self.inner.lock().unwrap().insert(*salt, (enc_key, mac_key));
        (enc_key, mac_key)
    }
}

/// Derive the 32-byte AES-256 page encryption key using PBKDF2-HMAC-SHA512.
pub fn derive_enc_key(raw_key: &[u8; 32], salt: &[u8; 16], params: &CryptoParams) -> [u8; 32] {
    let mut enc_key = [0u8; 32];
    pbkdf2_hmac::<Sha512>(raw_key, salt, params.kdf_iter, &mut enc_key);
    enc_key
}

/// Derive the 32-byte HMAC-SHA512 key (`salt XOR 0x3a`, 2 iterations).
pub fn derive_mac_key(enc_key: &[u8; 32], salt: &[u8; 16]) -> [u8; 32] {
    let mac_salt: [u8; 16] = std::array::from_fn(|i| salt[i] ^ 0x3a);
    let mut mac_key = [0u8; 32];
    pbkdf2_hmac::<Sha512>(enc_key, &mac_salt, 2, &mut mac_key);
    mac_key
}

/// Read the 16-byte per-file salt from page 0 of an encrypted WeChat database.
pub fn read_db_salt(db_path: &Path) -> Result<[u8; 16], CollectorError> {
    let mut f = File::open(db_path)?;
    let mut salt = [0u8; 16];
    f.read_exact(&mut salt)?;
    if &salt == SQLITE_HEADER {
        return Err(CollectorError::AlreadyDecrypted);
    }
    Ok(salt)
}

/// Verify HMAC-SHA512 and decrypt a single 0-indexed page.
///
/// For page 0, the leading 16-byte salt is omitted from the returned slice (caller prepends
/// `b"SQLite format 3\0"`). The trailing 80-byte reserve is preserved.
pub fn decrypt_page(
    page_buf: &[u8],
    enc_key: &[u8; 32],
    mac_key: &[u8; 32],
    page_num_0: u32,
    params: &CryptoParams,
) -> Result<Vec<u8>, CollectorError> {
    if page_buf.len() != params.page_size {
        return Err(CollectorError::FileTooSmall {
            expected: params.page_size,
            actual: page_buf.len(),
        });
    }

    let offset = if page_num_0 == 0 { params.salt_size } else { 0 };
    let hmac_data_end = params.page_size - params.reserve + params.iv_size;

    let mut mac = HmacSha512::new_from_slice(mac_key).expect("HMAC key length valid");
    mac.update(&page_buf[offset..hmac_data_end]);
    mac.update(&(page_num_0 + 1).to_le_bytes());
    let computed = mac.finalize().into_bytes();

    let stored = &page_buf[hmac_data_end..hmac_data_end + params.hmac_size];
    if computed[..params.hmac_size] != *stored {
        return Err(CollectorError::HmacMismatch {
            page_num: page_num_0,
        });
    }

    let iv_start = params.page_size - params.reserve;
    let iv = &page_buf[iv_start..iv_start + params.iv_size];

    let mut plain = page_buf[offset..iv_start].to_vec();
    Aes256CbcDec::new(enc_key.into(), iv.into())
        .decrypt_padded_mut::<NoPadding>(&mut plain)
        .map_err(|e| CollectorError::AesFailed(e.to_string()))?;

    plain.extend_from_slice(&page_buf[iv_start..params.page_size]);
    Ok(plain)
}

/// Decrypt an entire encrypted WeChat `.db` file into a standard plaintext SQLite file.
pub fn decrypt_db_to_file(
    encrypted_db: &Path,
    decrypted_out: &Path,
    raw_key: &[u8; 32],
    cache: &SaltKeyCache,
    params: &CryptoParams,
) -> Result<[u8; 16], CollectorError> {
    let file_len = fs::metadata(encrypted_db)?.len() as usize;
    if file_len < params.page_size {
        return Err(CollectorError::FileTooSmall {
            expected: params.page_size,
            actual: file_len,
        });
    }

    let mut reader = BufReader::new(File::open(encrypted_db)?);
    let mut first_page = vec![0u8; params.page_size];
    reader.read_exact(&mut first_page)?;

    if &first_page[..16] == SQLITE_HEADER {
        return Err(CollectorError::AlreadyDecrypted);
    }

    let mut salt = [0u8; 16];
    salt.copy_from_slice(&first_page[..16]);
    let (enc_key, mac_key) = cache.get_or_derive(raw_key, &salt, params);

    if let Some(parent) = decrypted_out.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut writer = BufWriter::new(File::create(decrypted_out)?);

    // Page 0: prepend standard SQLite header in place of salt.
    writer.write_all(SQLITE_HEADER)?;
    let p0 = decrypt_page(&first_page, &enc_key, &mac_key, 0, params)?;
    writer.write_all(&p0)?;

    let total_pages = file_len.div_ceil(params.page_size);
    let mut page_buf = vec![0u8; params.page_size];

    for page_num in 1..total_pages as u32 {
        let n = read_full_or_eof(&mut reader, &mut page_buf)?;
        if n == 0 {
            break;
        }
        if n < params.page_size {
            writer.write_all(&page_buf[..n])?;
            break;
        }
        if page_buf.iter().all(|&b| b == 0) {
            writer.write_all(&page_buf)?;
            continue;
        }
        let plain = decrypt_page(&page_buf, &enc_key, &mac_key, page_num, params)?;
        writer.write_all(&plain)?;
    }

    writer.flush()?;
    Ok(salt)
}

/// Decrypt committed frames from an encrypted `-wal` file and patch them into `decrypted_db`.
///
/// Uses SQLite WAL two-phase commit-boundary semantics: uncommitted trailing frames after
/// the last `commit_size > 0` frame are strictly ignored.
pub fn patch_wal_to_decrypted_db(
    encrypted_wal: &Path,
    decrypted_db: &Path,
    salt: &[u8; 16],
    raw_key: &[u8; 32],
    cache: &SaltKeyCache,
    params: &CryptoParams,
) -> Result<usize, CollectorError> {
    if !encrypted_wal.is_file() {
        return Ok(0);
    }
    let wal_len = fs::metadata(encrypted_wal)?.len() as usize;
    if wal_len < WAL_HEADER_SIZE {
        return Ok(0);
    }

    let mut wal_file = File::open(encrypted_wal)?;
    let mut hdr = [0u8; WAL_HEADER_SIZE];
    wal_file.read_exact(&mut hdr)?;

    let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    if magic != WAL_MAGIC_BE && magic != WAL_MAGIC_LE {
        return Err(CollectorError::InvalidWal(format!("bad magic 0x{magic:08x}")));
    }
    let wal_salt1 = u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
    let wal_salt2 = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);

    let frame_size = WAL_FRAME_HEADER_SIZE + params.page_size;
    let total_frames = (wal_len - WAL_HEADER_SIZE) / frame_size;
    let mut frame_hdr = [0u8; WAL_FRAME_HEADER_SIZE];

    // Phase 1: locate last valid committed frame.
    let mut last_commit_idx: Option<usize> = None;
    for i in 0..total_frames {
        let pos = (WAL_HEADER_SIZE + i * frame_size) as u64;
        wal_file.seek(SeekFrom::Start(pos))?;
        wal_file.read_exact(&mut frame_hdr)?;
        let (pgno, commit_size, s1, s2) = parse_frame_header(&frame_hdr);
        if pgno > 0 && pgno <= MAX_WAL_PAGE_NUMBER && s1 == wal_salt1 && s2 == wal_salt2 {
            if commit_size > 0 {
                last_commit_idx = Some(i);
            }
        }
    }

    let Some(last_commit) = last_commit_idx else {
        return Ok(0);
    };

    let (enc_key, mac_key) = cache.get_or_derive(raw_key, salt, params);
    let mut db_file = OpenOptions::new().read(true).write(true).open(decrypted_db)?;
    let mut page_buf = vec![0u8; params.page_size];
    let mut patched = 0usize;

    // Phase 2: apply frames 0..=last_commit sequentially.
    wal_file.seek(SeekFrom::Start(WAL_HEADER_SIZE as u64))?;
    for _ in 0..=last_commit {
        wal_file.read_exact(&mut frame_hdr)?;
        wal_file.read_exact(&mut page_buf)?;
        let (pgno, _commit_size, s1, s2) = parse_frame_header(&frame_hdr);

        if pgno == 0 || pgno > MAX_WAL_PAGE_NUMBER || s1 != wal_salt1 || s2 != wal_salt2 {
            continue;
        }
        if page_buf.iter().all(|&b| b == 0) {
            continue;
        }

        let page_num_0 = pgno - 1;
        let plain = decrypt_page(&page_buf, &enc_key, &mac_key, page_num_0, params)?;
        let offset = (page_num_0 as u64) * (params.page_size as u64);
        db_file.seek(SeekFrom::Start(offset))?;
        if page_num_0 == 0 {
            db_file.write_all(SQLITE_HEADER)?;
        }
        db_file.write_all(&plain)?;
        patched += 1;
    }

    db_file.flush()?;
    Ok(patched)
}

fn parse_frame_header(buf: &[u8; WAL_FRAME_HEADER_SIZE]) -> (u32, u32, u32, u32) {
    (
        u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]),
        u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]),
        u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]),
        u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
    )
}

fn read_full_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> Result<usize, std::io::Error> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;

    type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;

    fn encrypt_test_page(
        plain: &[u8],
        enc_key: &[u8; 32],
        mac_key: &[u8; 32],
        page_num_0: u32,
        salt: Option<&[u8; 16]>,
        params: &CryptoParams,
    ) -> Vec<u8> {
        let iv = [0x24u8; 16];
        let offset = if page_num_0 == 0 { params.salt_size } else { 0 };
        let data_len = params.page_size - params.reserve - offset;
        let mut buf = vec![0u8; data_len];
        let copy_len = plain.len().min(data_len);
        buf[..copy_len].copy_from_slice(&plain[..copy_len]);

        Aes256CbcEnc::new(enc_key.into(), (&iv).into())
            .encrypt_padded_mut::<NoPadding>(&mut buf, data_len)
            .unwrap();

        let mut page = vec![0u8; params.page_size];
        if page_num_0 == 0 {
            page[..16].copy_from_slice(salt.unwrap());
        }
        page[offset..offset + data_len].copy_from_slice(&buf);
        let iv_start = params.page_size - params.reserve;
        page[iv_start..iv_start + 16].copy_from_slice(&iv);

        let hmac_end = iv_start + 16;
        let mut mac = HmacSha512::new_from_slice(mac_key).unwrap();
        mac.update(&page[offset..hmac_end]);
        mac.update(&(page_num_0 + 1).to_le_bytes());
        let tag = mac.finalize().into_bytes();
        page[hmac_end..hmac_end + 64].copy_from_slice(&tag[..64]);
        page
    }

    #[test]
    fn roundtrip_db_and_wal_commit_boundary() {
        // Fast test params using fewer PBKDF2 rounds while preserving exact page/HMAC geometry.
        let mut params = CryptoParams::MACOS_4_X;
        params.kdf_iter = 64;

        let raw_key = [0x5Au8; 32];
        let salt = [0x11u8; 16];
        let cache = SaltKeyCache::new();
        let (enc_key, mac_key) = cache.get_or_derive(&raw_key, &salt, &params);

        let dir = tempfile::tempdir().unwrap();
        let enc_db = dir.path().join("msg.db");
        let dec_db = dir.path().join("msg_dec.db");

        let p0 = encrypt_test_page(b"page-0-init", &enc_key, &mac_key, 0, Some(&salt), &params);
        let p1 = encrypt_test_page(b"page-1-init", &enc_key, &mac_key, 1, None, &params);
        fs::write(&enc_db, [p0, p1].concat()).unwrap();

        let read_salt = decrypt_db_to_file(&enc_db, &dec_db, &raw_key, &cache, &params).unwrap();
        assert_eq!(read_salt, salt);

        // Build WAL with 1 committed update to page 2 (0-indexed 1) + 1 uncommitted trailing frame to page 2.
        let p1_committed =
            encrypt_test_page(b"page-1-committed", &enc_key, &mac_key, 1, None, &params);
        let p1_uncommitted =
            encrypt_test_page(b"page-1-uncommit!", &enc_key, &mac_key, 1, None, &params);

        let s1 = 0x1020_3040u32;
        let s2 = 0x5060_7080u32;
        let mut wal = vec![0u8; WAL_HEADER_SIZE];
        wal[0..4].copy_from_slice(&WAL_MAGIC_BE.to_be_bytes());
        wal[16..20].copy_from_slice(&s1.to_be_bytes());
        wal[20..24].copy_from_slice(&s2.to_be_bytes());

        for (pgno, commit, page) in [(2u32, 2u32, &p1_committed), (2u32, 0u32, &p1_uncommitted)] {
            let mut fh = [0u8; WAL_FRAME_HEADER_SIZE];
            fh[0..4].copy_from_slice(&pgno.to_be_bytes());
            fh[4..8].copy_from_slice(&commit.to_be_bytes());
            fh[8..12].copy_from_slice(&s1.to_be_bytes());
            fh[12..16].copy_from_slice(&s2.to_be_bytes());
            wal.extend_from_slice(&fh);
            wal.extend_from_slice(page);
        }

        let wal_path = dir.path().join("msg.db-wal");
        fs::write(&wal_path, &wal).unwrap();

        let patched =
            patch_wal_to_decrypted_db(&wal_path, &dec_db, &salt, &raw_key, &cache, &params)
                .unwrap();
        assert_eq!(patched, 1, "uncommitted trailing frame must be ignored");

        let out = fs::read(&dec_db).unwrap();
        assert_eq!(&out[..16], SQLITE_HEADER);
        assert_eq!(&out[16..27], b"page-0-init");
        assert_eq!(&out[4096..4096 + 16], b"page-1-committed");
    }
}
