//! Minimal, auditable read-only `sqlite3_vfs` for zero-temp-file, zero-hydration SQLite /
//! SQLCipher 4.x database access with an in-memory committed WAL frame overlay.
//!
//! Kept in its own tiny workspace crate so the main `wx-db` / `wx-collector` crates retain
//! `#![forbid(unsafe_code)]`.
use std::{
    collections::HashMap,
    ffi::{c_char, c_int, c_void, CStr, CString},
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, ensure, Context, Result};
use rusqlite::{ffi, Connection, OpenFlags};

pub const PAGE_SIZE: usize = 4096;
pub const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
pub const WAL_HEADER_SIZE: usize = 32;
pub const WAL_FRAME_HEADER_SIZE: usize = 24;
pub const WAL_MAGIC_LE: u32 = 0x377f_0682;
pub const WAL_MAGIC_BE: u32 = 0x377f_0683;

const MAX_CACHE_BYTES: usize = 1024 * 1024; // <= 1 MiB decrypted page cache per open connection
const MIN_LRU_PAGES: usize = 16;
const MAX_LRU_PAGES: usize = 256;
const WAL_SCAN_BUF_BYTES: usize = 64 * 1024;
const VFS_NAME: &str = "wxdb_sqlcipher_ro";

/// Callback that decrypts one `page_size`-byte page (0-based `page_num`) into a plaintext SQLite page.
pub type PageDecryptFn = Box<dyn Fn(u32, &[u8]) -> Result<Vec<u8>> + Send + Sync>;

/// Parse SQLite `page_size` from page 0 bytes `0..18` (handling `1 => 65536`).
/// Returns `None` if the header does not begin with `SQLite format 3\0` (e.g. encrypted SQLCipher
/// page 0) or if the decoded size is not a valid SQLite power-of-two page size in `512..=65536`.
pub fn parse_sqlite_page_size(header: &[u8]) -> Option<usize> {
    if header.len() < 18 || &header[..16] != SQLITE_HEADER {
        return None;
    }
    let raw = u16::from_be_bytes([header[16], header[17]]);
    let ps = if raw == 1 { 65536 } else { raw as usize };
    if (512..=65536).contains(&ps) && ps.is_power_of_two() {
        Some(ps)
    } else {
        None
    }
}

/// Detect SQLite `page_size` from an already-opened database file (reading bytes `0..18` and
/// rewinding to offset `0`). Defaults to `4096` for encrypted SQLCipher pages whose header is
/// ciphertext rather than `SQLite format 3\0`.
pub fn detect_db_page_size(db_file: &mut File) -> Result<usize> {
    let mut hdr = [0u8; 18];
    db_file.seek(SeekFrom::Start(0))?;
    db_file.read_exact(&mut hdr)?;
    db_file.seek(SeekFrom::Start(0))?;
    Ok(parse_sqlite_page_size(&hdr).unwrap_or(PAGE_SIZE))
}

/// SQLite WAL cumulative checksum over 8-byte aligned slices.
pub fn wal_checksum(data: &[u8], init: (u32, u32), big_endian: bool) -> (u32, u32) {
    let (mut s0, mut s1) = init;
    for chunk in data.as_chunks::<8>().0 {
        let (x0, x1) = if big_endian {
            (
                u32::from_be_bytes(chunk[0..4].try_into().unwrap()),
                u32::from_be_bytes(chunk[4..8].try_into().unwrap()),
            )
        } else {
            (
                u32::from_le_bytes(chunk[0..4].try_into().unwrap()),
                u32::from_le_bytes(chunk[4..8].try_into().unwrap()),
            )
        };
        s0 = s0.wrapping_add(x0).wrapping_add(s1);
        s1 = s1.wrapping_add(x1).wrapping_add(s0);
    }
    (s0, s1)
}

/// Validated 32-byte SQLite WAL header metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalHeader {
    pub page_size: usize,
    pub big_endian_cksum: bool,
    pub salt1: [u8; 4],
    pub salt2: [u8; 4],
    pub checksum: (u32, u32),
}

/// Parse and checksum-verify a 32-byte SQLite WAL header.
///
/// Returns `Ok(None)` when the magic bytes do not match a SQLite WAL header.
/// Returns `Err(...)` when the WAL magic is valid but the header checksum mismatches (e.g. a
/// concurrent writer is mid-reset).
pub fn parse_wal_header(hdr: &[u8; WAL_HEADER_SIZE]) -> Result<Option<WalHeader>> {
    let magic = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
    let big_endian_cksum = match magic {
        WAL_MAGIC_LE => false,
        WAL_MAGIC_BE => true,
        _ => return Ok(None),
    };
    let computed = wal_checksum(&hdr[..24], (0, 0), big_endian_cksum);
    let stored = (
        u32::from_be_bytes(hdr[24..28].try_into().unwrap()),
        u32::from_be_bytes(hdr[28..32].try_into().unwrap()),
    );
    if computed != stored {
        bail!("WAL header checksum mismatch");
    }
    let page_size = u32::from_be_bytes(hdr[8..12].try_into().unwrap()) as usize;
    let salt1: [u8; 4] = hdr[16..20].try_into().unwrap();
    let salt2: [u8; 4] = hdr[20..24].try_into().unwrap();
    Ok(Some(WalHeader {
        page_size,
        big_endian_cksum,
        salt1,
        salt2,
        checksum: computed,
    }))
}

/// Validated metadata for a single SQLite WAL frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalFrameMeta {
    /// 1-based SQLite page number.
    pub pgno: u32,
    /// Database size in pages for a commit frame, or `0` for non-commit frames.
    pub commit_size: u32,
    /// Running cumulative checksum after this frame.
    pub checksum: (u32, u32),
}

/// Outcome of verifying a single raw WAL frame against the header salts and running checksum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalFrameCheck {
    Valid(WalFrameMeta),
    SaltMismatch,
    ChecksumMismatch,
}

/// Verify one raw WAL frame (`WAL_FRAME_HEADER_SIZE + page_size` bytes) against `header` salts
/// and `running_cksum`.
pub fn verify_wal_frame(
    frame_buf: &[u8],
    header: &WalHeader,
    running_cksum: (u32, u32),
) -> WalFrameCheck {
    if frame_buf.len() < WAL_FRAME_HEADER_SIZE {
        return WalFrameCheck::ChecksumMismatch;
    }
    if frame_buf[8..12] != header.salt1 || frame_buf[12..16] != header.salt2 {
        return WalFrameCheck::SaltMismatch;
    }
    let pgno = u32::from_be_bytes(frame_buf[0..4].try_into().unwrap());
    let commit_size = u32::from_be_bytes(frame_buf[4..8].try_into().unwrap());
    let stored_s0 = u32::from_be_bytes(frame_buf[16..20].try_into().unwrap());
    let stored_s1 = u32::from_be_bytes(frame_buf[20..24].try_into().unwrap());

    let c1 = wal_checksum(&frame_buf[0..8], running_cksum, header.big_endian_cksum);
    let c2 = wal_checksum(
        &frame_buf[WAL_FRAME_HEADER_SIZE..],
        c1,
        header.big_endian_cksum,
    );
    if c2 != (stored_s0, stored_s1) {
        return WalFrameCheck::ChecksumMismatch;
    }
    WalFrameCheck::Valid(WalFrameMeta {
        pgno,
        commit_size,
        checksum: c2,
    })
}

/// Compact index of all committed frames in a `-wal` file (stores frame indices only, zero page
/// bytes cached in RAM).
#[derive(Debug)]
pub struct CommittedWalIndex {
    pub header: WalHeader,
    /// Number of frames up to and including the last committed transaction frame.
    pub committed_frames: usize,
    /// Cumulative checksum at `committed_frames`.
    pub committed_cksum: (u32, u32),
    /// Database size in pages reported by the last commit frame.
    pub committed_db_pages: Option<u32>,
    /// Latest committed `1-based pgno -> 0-based frame_idx`.
    pub page_frames: HashMap<u32, usize>,
}

impl CommittedWalIndex {
    /// Convert `1-based pgno -> frame_idx` into VFS's `0-based page_num -> byte_offset` map.
    pub fn to_vfs_offsets(&self, page_size: usize) -> HashMap<u32, u64> {
        let frame_size = WAL_FRAME_HEADER_SIZE + page_size;
        self.page_frames
            .iter()
            .filter(|(&pgno, _)| pgno > 0)
            .map(|(&pgno, &frame_idx)| {
                (
                    pgno - 1,
                    (WAL_HEADER_SIZE + frame_idx * frame_size + WAL_FRAME_HEADER_SIZE) as u64,
                )
            })
            .collect()
    }
}

/// Scan an already-opened `-wal` file from offset `0` and index every committed frame using
/// SQLite's salt + cumulative checksum validation.
///
/// Returns `Ok(None)` if the file is shorter than one header or does not have a valid WAL magic.
/// Returns `Err(...)` if the WAL header checksum fails or the WAL's declared `page_size` conflicts
/// with `page_size`.
pub fn scan_committed_wal(wf: &mut File, page_size: usize) -> Result<Option<CommittedWalIndex>> {
    let frame_size = WAL_FRAME_HEADER_SIZE + page_size;
    let len = wf.metadata()?.len() as usize;
    if len < WAL_HEADER_SIZE {
        return Ok(None);
    }
    wf.seek(SeekFrom::Start(0))?;
    let mut hdr_bytes = [0u8; WAL_HEADER_SIZE];
    if wf.read_exact(&mut hdr_bytes).is_err() {
        return Ok(None);
    }
    let Some(header) = parse_wal_header(&hdr_bytes)? else {
        return Ok(None);
    };
    if header.page_size != 0 && header.page_size != page_size {
        bail!(
            "WAL page_size ({}) does not match database page_size ({page_size})",
            header.page_size
        );
    }

    let total_frames = (len - WAL_HEADER_SIZE) / frame_size;
    let mut running_cksum = header.checksum;
    let mut committed_frames = 0usize;
    let mut committed_cksum = header.checksum;
    let mut committed_db_pages: Option<u32> = None;
    let mut pending: Vec<(u32, usize)> = Vec::new();
    let mut page_frames: HashMap<u32, usize> = HashMap::new();

    if total_frames > 0 {
        let mut frame_buf = vec![0u8; frame_size];
        let mut buffered = BufReader::with_capacity(WAL_SCAN_BUF_BYTES, wf);
        for frame_idx in 0..total_frames {
            if buffered.read_exact(&mut frame_buf).is_err() {
                break;
            }
            let WalFrameCheck::Valid(meta) = verify_wal_frame(&frame_buf, &header, running_cksum)
            else {
                break;
            };
            running_cksum = meta.checksum;
            if meta.pgno > 0 {
                pending.push((meta.pgno, frame_idx));
            }
            if meta.commit_size > 0 {
                committed_frames = frame_idx + 1;
                committed_cksum = running_cksum;
                committed_db_pages = Some(meta.commit_size);
                for (pgno, idx) in pending.drain(..) {
                    page_frames.insert(pgno, idx);
                }
            }
        }
    }

    Ok(Some(CommittedWalIndex {
        header,
        committed_frames,
        committed_cksum,
        committed_db_pages,
        page_frames,
    }))
}

struct OpenSpec {
    db_file: File,
    wal_file: Option<File>,
    /// Map of 0-based `page_num` -> byte offset of the `page_size`-byte page inside `wal_file`.
    wal_page_offsets: HashMap<u32, u64>,
    page_size: usize,
    total_pages: u32,
    decrypt_page: Option<PageDecryptFn>,
}

struct FileState {
    db_file: File,
    wal_file: Option<File>,
    wal_page_offsets: HashMap<u32, u64>,
    page_size: usize,
    lru_cap: usize,
    total_pages: u32,
    decrypt_page: Option<PageDecryptFn>,
    /// Bounded LRU cache: 0-based `page_num` -> `(last_tick, plaintext page)`.
    cache: HashMap<u32, (u64, Vec<u8>)>,
    clock: u64,
}

impl FileState {
    fn from_spec(spec: OpenSpec) -> Self {
        let lru_cap = (MAX_CACHE_BYTES / spec.page_size).clamp(MIN_LRU_PAGES, MAX_LRU_PAGES);
        Self {
            db_file: spec.db_file,
            wal_file: spec.wal_file,
            wal_page_offsets: spec.wal_page_offsets,
            page_size: spec.page_size,
            lru_cap,
            total_pages: spec.total_pages,
            decrypt_page: spec.decrypt_page,
            cache: HashMap::with_capacity(lru_cap.min(64)),
            clock: 0,
        }
    }

    fn read_page(&mut self, page_num: u32) -> Result<&[u8]> {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if self.cache.contains_key(&page_num) {
            let entry = self.cache.get_mut(&page_num).expect("checked contains_key");
            entry.0 = tick;
            return Ok(entry.1.as_slice());
        }

        let mut raw = vec![0u8; self.page_size];
        let mut read_from_wal = false;
        if let Some(&wal_off) = self.wal_page_offsets.get(&page_num) {
            if let Some(ref mut wf) = self.wal_file {
                wf.seek(SeekFrom::Start(wal_off))?;
                wf.read_exact(&mut raw)?;
                read_from_wal = true;
            }
        }
        if !read_from_wal {
            let off = (page_num as u64) * (self.page_size as u64);
            self.db_file.seek(SeekFrom::Start(off))?;
            self.db_file.read_exact(&mut raw)?;
        }

        let mut plain = match self.decrypt_page {
            Some(ref f) => {
                let dec = f(page_num, &raw)?;
                ensure!(
                    dec.len() == self.page_size,
                    "decrypted page {page_num} length {} != page_size {}",
                    dec.len(),
                    self.page_size
                );
                dec
            }
            None => raw,
        };

        // Patch SQLite header page (page 0) from WAL mode (2, 2) to rollback journal mode (1, 1)
        // because committed WAL frames are already overlaid by this read-only VFS.
        if page_num == 0 && plain.len() >= 20 {
            plain[18] = 1;
            plain[19] = 1;
        }

        if self.cache.len() >= self.lru_cap {
            if let Some((&evict_key, _)) = self.cache.iter().min_by_key(|(_, (t, _))| *t) {
                self.cache.remove(&evict_key);
            }
        }
        self.cache.insert(page_num, (tick, plain));
        Ok(self.cache.get(&page_num).expect("just inserted").1.as_slice())
    }
}

#[repr(C)]
struct VfsFile {
    base: ffi::sqlite3_file,
    inner: *mut FileState,
}

static PENDING_OPENS: OnceLock<Mutex<HashMap<String, OpenSpec>>> = OnceLock::new();
static NEXT_VIRTUAL_ID: AtomicU64 = AtomicU64::new(1);
static VFS_REGISTERED: OnceLock<std::result::Result<(), c_int>> = OnceLock::new();

fn pending_opens() -> &'static Mutex<HashMap<String, OpenSpec>> {
    PENDING_OPENS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct PendingGuard(String);
impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = pending_opens().lock() {
            map.remove(&self.0);
        }
    }
}

fn ensure_vfs_registered() -> Result<()> {
    let res = *VFS_REGISTERED.get_or_init(|| {
        let name_cstr = CString::new(VFS_NAME).expect("static VFS name has no NUL");
        let vfs = Box::new(ffi::sqlite3_vfs {
            iVersion: 2,
            szOsFile: std::mem::size_of::<VfsFile>() as c_int,
            mxPathname: 256,
            pNext: std::ptr::null_mut(),
            zName: name_cstr.into_raw(), // leaked intentionally for process lifetime
            pAppData: std::ptr::null_mut(),
            xOpen: Some(vfs_open),
            xDelete: Some(vfs_delete),
            xAccess: Some(vfs_access),
            xFullPathname: Some(vfs_full_pathname),
            xDlOpen: None,
            xDlError: None,
            xDlSym: None,
            xDlClose: None,
            xRandomness: Some(vfs_randomness),
            xSleep: Some(vfs_sleep),
            xCurrentTime: Some(vfs_current_time),
            xGetLastError: Some(vfs_get_last_error),
            xCurrentTimeInt64: Some(vfs_current_time_int64),
            xSetSystemCall: None,
            xGetSystemCall: None,
            xNextSystemCall: None,
        });
        let raw_vfs = Box::into_raw(vfs);
        // SAFETY: `raw_vfs` lives for the entire process lifetime and `makeDflt = 0` keeps the
        // system default VFS untouched.
        let rc = unsafe { ffi::sqlite3_vfs_register(raw_vfs, 0) };
        if rc == ffi::SQLITE_OK {
            Ok(())
        } else {
            Err(rc)
        }
    });
    if let Err(rc) = res {
        bail!("sqlite3_vfs_register({VFS_NAME}) failed with rc={rc}");
    }
    Ok(())
}

/// Open an already-opened `.db` file (plus optional `-wal` file and committed WAL page offset map)
/// as a read-only `rusqlite::Connection` backed by an on-demand decrypting `sqlite3_vfs`.
///
/// Automatically detects SQLite `page_size` from page 0 bytes `16..18` (`1 => 65536`), defaulting
/// to `4096` for encrypted pages. Performs zero temporary disk writes and keeps decrypted memory
/// bounded to ~1 MiB per connection.
pub fn open_readonly_with_wal(
    mut db_file: File,
    wal_file: Option<File>,
    wal_page_offsets: HashMap<u32, u64>,
    total_pages: u32,
    decrypt_page: Option<PageDecryptFn>,
) -> Result<Connection> {
    ensure!(total_pages >= 1, "database must contain at least 1 page");
    ensure_vfs_registered()?;

    let page_size = if decrypt_page.is_some() {
        PAGE_SIZE
    } else {
        detect_db_page_size(&mut db_file).unwrap_or(PAGE_SIZE)
    };

    let id = NEXT_VIRTUAL_ID.fetch_add(1, Ordering::Relaxed);
    let virtual_name = format!("wxdb-ro://{id}");
    {
        let mut map = pending_opens()
            .lock()
            .map_err(|_| anyhow::anyhow!("pending VFS opens mutex poisoned"))?;
        map.insert(
            virtual_name.clone(),
            OpenSpec {
                db_file,
                wal_file,
                wal_page_offsets,
                page_size,
                total_pages,
                decrypt_page,
            },
        );
    }
    let _guard = PendingGuard(virtual_name.clone());

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags_and_vfs(&virtual_name, flags, VFS_NAME)
        .context("failed to open read-only SQLCipher VFS connection")?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA temp_store = MEMORY;")?;
    Ok(conn)
}

static IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(io_close),
    xRead: Some(io_read),
    xWrite: Some(io_write),
    xTruncate: Some(io_truncate),
    xSync: Some(io_sync),
    xFileSize: Some(io_file_size),
    xLock: Some(io_lock),
    xUnlock: Some(io_unlock),
    xCheckReservedLock: Some(io_check_reserved_lock),
    xFileControl: Some(io_file_control),
    xSectorSize: Some(io_sector_size),
    xDeviceCharacteristics: Some(io_device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

unsafe extern "C" fn vfs_open(
    _p_vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    p_file: *mut ffi::sqlite3_file,
    _flags: c_int,
    p_out_flags: *mut c_int,
) -> c_int {
    if p_file.is_null() {
        return ffi::SQLITE_CANTOPEN;
    }
    (*p_file).pMethods = std::ptr::null();
    if z_name.is_null() {
        return ffi::SQLITE_CANTOPEN;
    }
    let Ok(name) = CStr::from_ptr(z_name).to_str() else {
        return ffi::SQLITE_CANTOPEN;
    };
    let spec = match pending_opens().lock() {
        Ok(mut map) => map.remove(name),
        Err(_) => return ffi::SQLITE_CANTOPEN,
    };
    let Some(spec) = spec else {
        return ffi::SQLITE_CANTOPEN;
    };

    let vf = &mut *(p_file as *mut VfsFile);
    vf.base.pMethods = &IO_METHODS;
    vf.inner = Box::into_raw(Box::new(FileState::from_spec(spec)));
    if !p_out_flags.is_null() {
        *p_out_flags = ffi::SQLITE_OPEN_READONLY | ffi::SQLITE_OPEN_MAIN_DB;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_delete(
    _p_vfs: *mut ffi::sqlite3_vfs,
    _z_name: *const c_char,
    _sync_dir: c_int,
) -> c_int {
    ffi::SQLITE_IOERR_DELETE
}

unsafe extern "C" fn vfs_access(
    _p_vfs: *mut ffi::sqlite3_vfs,
    _z_name: *const c_char,
    _flags: c_int,
    p_res_out: *mut c_int,
) -> c_int {
    if !p_res_out.is_null() {
        // Report no journal / WAL / SHM sidecars exist so SQLite uses our overlaid snapshot as-is.
        *p_res_out = 0;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_full_pathname(
    _p_vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    n_out: c_int,
    z_out: *mut c_char,
) -> c_int {
    if z_name.is_null() || z_out.is_null() || n_out <= 0 {
        return ffi::SQLITE_CANTOPEN;
    }
    let src = CStr::from_ptr(z_name).to_bytes();
    let max_copy = (n_out as usize) - 1;
    if src.len() > max_copy {
        return ffi::SQLITE_CANTOPEN;
    }
    std::ptr::copy_nonoverlapping(src.as_ptr(), z_out as *mut u8, src.len());
    *z_out.add(src.len()) = 0;
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_randomness(
    _p_vfs: *mut ffi::sqlite3_vfs,
    n_byte: c_int,
    z_out: *mut c_char,
) -> c_int {
    if n_byte <= 0 || z_out.is_null() {
        return 0;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    let mut state = nanos ^ 0xa076_1d64_78bd_642f;
    let slice = std::slice::from_raw_parts_mut(z_out as *mut u8, n_byte as usize);
    for b in slice.iter_mut() {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (state >> 32) as u8;
    }
    n_byte
}

unsafe extern "C" fn vfs_sleep(_p_vfs: *mut ffi::sqlite3_vfs, microseconds: c_int) -> c_int {
    if microseconds > 0 {
        std::thread::sleep(Duration::from_micros(microseconds as u64));
    }
    microseconds
}

unsafe extern "C" fn vfs_current_time(
    _p_vfs: *mut ffi::sqlite3_vfs,
    pr_now: *mut f64,
) -> c_int {
    if !pr_now.is_null() {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        *pr_now = 2440587.5 + secs / 86400.0;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_current_time_int64(
    _p_vfs: *mut ffi::sqlite3_vfs,
    pi_now: *mut ffi::sqlite3_int64,
) -> c_int {
    if !pi_now.is_null() {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        *pi_now = 210866760000000i64.saturating_add(ms);
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn vfs_get_last_error(
    _p_vfs: *mut ffi::sqlite3_vfs,
    n_buf: c_int,
    z_buf: *mut c_char,
) -> c_int {
    if n_buf > 0 && !z_buf.is_null() {
        *z_buf = 0;
    }
    0
}

unsafe extern "C" fn io_close(p_file: *mut ffi::sqlite3_file) -> c_int {
    if !p_file.is_null() {
        let vf = &mut *(p_file as *mut VfsFile);
        if !vf.inner.is_null() {
            drop(Box::from_raw(vf.inner));
            vf.inner = std::ptr::null_mut();
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_read(
    p_file: *mut ffi::sqlite3_file,
    z_buf: *mut c_void,
    i_amt: c_int,
    i_ofst: ffi::sqlite3_int64,
) -> c_int {
    if p_file.is_null() || z_buf.is_null() || i_amt < 0 || i_ofst < 0 {
        return ffi::SQLITE_IOERR_READ;
    }
    let vf = &mut *(p_file as *mut VfsFile);
    if vf.inner.is_null() {
        return ffi::SQLITE_IOERR_READ;
    }
    let state = &mut *vf.inner;
    let ps = state.page_size;
    let total_bytes = (state.total_pages as u64) * (ps as u64);
    let out = std::slice::from_raw_parts_mut(z_buf as *mut u8, i_amt as usize);

    let start = i_ofst as u64;
    if start >= total_bytes {
        out.fill(0);
        return ffi::SQLITE_IOERR_SHORT_READ;
    }

    let mut pos = start;
    let mut dst_off = 0usize;
    let avail_end = total_bytes.min(start.saturating_add(i_amt as u64));
    while pos < avail_end {
        let page_num = (pos / (ps as u64)) as u32;
        let in_page = (pos % (ps as u64)) as usize;
        let to_copy = ((avail_end - pos) as usize).min(ps - in_page);
        let page = match state.read_page(page_num) {
            Ok(p) => p,
            Err(_) => {
                out[dst_off..].fill(0);
                return ffi::SQLITE_IOERR_READ;
            }
        };
        out[dst_off..dst_off + to_copy].copy_from_slice(&page[in_page..in_page + to_copy]);
        pos += to_copy as u64;
        dst_off += to_copy;
    }

    if dst_off < out.len() {
        out[dst_off..].fill(0);
        return ffi::SQLITE_IOERR_SHORT_READ;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_write(
    _p_file: *mut ffi::sqlite3_file,
    _z_buf: *const c_void,
    _i_amt: c_int,
    _i_ofst: ffi::sqlite3_int64,
) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn io_truncate(
    _p_file: *mut ffi::sqlite3_file,
    _size: ffi::sqlite3_int64,
) -> c_int {
    ffi::SQLITE_READONLY
}

unsafe extern "C" fn io_sync(_p_file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_file_size(
    p_file: *mut ffi::sqlite3_file,
    p_size: *mut ffi::sqlite3_int64,
) -> c_int {
    if p_file.is_null() || p_size.is_null() {
        return ffi::SQLITE_IOERR_FSTAT;
    }
    let vf = &*(p_file as *const VfsFile);
    if vf.inner.is_null() {
        return ffi::SQLITE_IOERR_FSTAT;
    }
    let state = &*vf.inner;
    *p_size = (state.total_pages as i64) * (state.page_size as i64);
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_lock(_p_file: *mut ffi::sqlite3_file, _lock: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_unlock(_p_file: *mut ffi::sqlite3_file, _lock: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_check_reserved_lock(
    _p_file: *mut ffi::sqlite3_file,
    p_res_out: *mut c_int,
) -> c_int {
    if !p_res_out.is_null() {
        *p_res_out = 0;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn io_file_control(
    _p_file: *mut ffi::sqlite3_file,
    op: c_int,
    p_arg: *mut c_void,
) -> c_int {
    match op {
        ffi::SQLITE_FCNTL_SIZE_HINT => ffi::SQLITE_OK,
        ffi::SQLITE_FCNTL_MMAP_SIZE => {
            if !p_arg.is_null() {
                *(p_arg as *mut ffi::sqlite3_int64) = 0;
            }
            ffi::SQLITE_OK
        }
        _ => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn io_sector_size(p_file: *mut ffi::sqlite3_file) -> c_int {
    if !p_file.is_null() {
        let vf = &*(p_file as *const VfsFile);
        if !vf.inner.is_null() {
            return (*vf.inner).page_size as c_int;
        }
    }
    PAGE_SIZE as c_int
}

unsafe extern "C" fn io_device_characteristics(_p_file: *mut ffi::sqlite3_file) -> c_int {
    ffi::SQLITE_IOCAP_IMMUTABLE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_wal_overlay_roundtrip(page_size: usize) -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "wx_vfs_test_{page_size}_{}",
            NEXT_VIRTUAL_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("sample.db");
        {
            let c = Connection::open(&db_path)?;
            c.execute_batch(&format!(
                "PRAGMA page_size = {page_size};
                 PRAGMA journal_mode = WAL;
                 CREATE TABLE kv(k INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO kv VALUES (1, 'alpha'), (2, 'beta');"
            ))?;
            // Checkpoint once, then add a WAL-only row while holding a second reader so it stays in -wal.
            let _ = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            let _reader = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let _tx_lock = _reader.prepare("SELECT count(*) FROM kv")?;
            c.execute("INSERT INTO kv VALUES (3, 'wal_row')", [])?;

            let wal_path = dir.join("sample.db-wal");
            let mut db_file = File::open(&db_path)?;
            let detected_ps = detect_db_page_size(&mut db_file)?;
            assert_eq!(detected_ps, page_size);
            let main_pages = (std::fs::metadata(&db_path)?.len() / page_size as u64) as u32;

            let mut wf = File::open(&wal_path)?;
            let idx = scan_committed_wal(&mut wf, page_size)?
                .expect("WAL must contain committed frames");
            let offsets = idx.to_vfs_offsets(page_size);
            let total_pages = idx.committed_db_pages.unwrap_or(main_pages).max(1);

            let ro = open_readonly_with_wal(db_file, Some(wf), offsets, total_pages, None)?;
            let count: i64 = ro.query_row("SELECT count(*) FROM kv", [], |r| r.get(0))?;
            assert_eq!(count, 3);
            let v3: String = ro.query_row("SELECT v FROM kv WHERE k = 3", [], |r| r.get(0))?;
            assert_eq!(v3, "wal_row");
            assert!(
                ro.execute("INSERT INTO kv VALUES (4, 'nope')", []).is_err(),
                "VFS connection must reject writes"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn opens_plaintext_wal_db_readonly_with_wal_overlay_and_rejects_writes() -> Result<()> {
        run_wal_overlay_roundtrip(4096)
    }

    #[test]
    fn opens_non_4k_and_64k_page_size_wal_dbs_readonly() -> Result<()> {
        run_wal_overlay_roundtrip(16384)?;
        run_wal_overlay_roundtrip(65536)?;
        Ok(())
    }
}
