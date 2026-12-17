//! Minimal, auditable read-only `sqlite3_vfs` for zero-temp-file, zero-hydration SQLite /
//! SQLCipher 4.x database access with an in-memory committed WAL frame overlay.
//!
//! Kept in its own tiny workspace crate so the main `wx-db` crate retains `#![forbid(unsafe_code)]`.
use std::{
    collections::HashMap,
    ffi::{c_char, c_int, c_void, CStr, CString},
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, ensure, Context, Result};
use rusqlite::{ffi, Connection, OpenFlags};

pub const PAGE_SIZE: usize = 4096;
const LRU_PAGE_CAP: usize = 256; // <= 1 MiB decrypted page cache per open connection
const VFS_NAME: &str = "wxdb_sqlcipher_ro";

/// Callback that decrypts one 4096-byte page (0-based `page_num`) into a plaintext SQLite page.
pub type PageDecryptFn =
    Box<dyn Fn(u32, &[u8; PAGE_SIZE]) -> Result<[u8; PAGE_SIZE]> + Send + Sync>;

struct OpenSpec {
    db_file: File,
    wal_file: Option<File>,
    /// Map of 0-based `page_num` -> byte offset of the 4096-byte page inside `wal_file`.
    wal_page_offsets: HashMap<u32, u64>,
    total_pages: u32,
    decrypt_page: Option<PageDecryptFn>,
}

struct FileState {
    db_file: File,
    wal_file: Option<File>,
    wal_page_offsets: HashMap<u32, u64>,
    total_pages: u32,
    decrypt_page: Option<PageDecryptFn>,
    /// Bounded LRU cache: 0-based `page_num` -> `(last_tick, plaintext 4 KiB page)`.
    cache: HashMap<u32, (u64, [u8; PAGE_SIZE])>,
    clock: u64,
}

impl FileState {
    fn from_spec(spec: OpenSpec) -> Self {
        Self {
            db_file: spec.db_file,
            wal_file: spec.wal_file,
            wal_page_offsets: spec.wal_page_offsets,
            total_pages: spec.total_pages,
            decrypt_page: spec.decrypt_page,
            cache: HashMap::with_capacity(LRU_PAGE_CAP.min(64)),
            clock: 0,
        }
    }

    fn read_page(&mut self, page_num: u32) -> Result<&[u8; PAGE_SIZE]> {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if self.cache.contains_key(&page_num) {
            let entry = self.cache.get_mut(&page_num).expect("checked contains_key");
            entry.0 = tick;
            return Ok(&entry.1);
        }

        let mut raw = [0u8; PAGE_SIZE];
        let mut read_from_wal = false;
        if let Some(&wal_off) = self.wal_page_offsets.get(&page_num) {
            if let Some(ref mut wf) = self.wal_file {
                wf.seek(SeekFrom::Start(wal_off))?;
                wf.read_exact(&mut raw)?;
                read_from_wal = true;
            }
        }
        if !read_from_wal {
            let off = (page_num as u64) * (PAGE_SIZE as u64);
            self.db_file.seek(SeekFrom::Start(off))?;
            self.db_file.read_exact(&mut raw)?;
        }

        let mut plain = match self.decrypt_page {
            Some(ref f) => f(page_num, &raw)?,
            None => raw,
        };

        // Patch SQLite header page (page 0) from WAL mode (2, 2) to rollback journal mode (1, 1)
        // because committed WAL frames are already overlaid by this read-only VFS.
        if page_num == 0 {
            plain[18] = 1;
            plain[19] = 1;
        }

        if self.cache.len() >= LRU_PAGE_CAP {
            if let Some((&evict_key, _)) = self.cache.iter().min_by_key(|(_, (t, _))| *t) {
                self.cache.remove(&evict_key);
            }
        }
        self.cache.insert(page_num, (tick, plain));
        Ok(&self.cache.get(&page_num).expect("just inserted").1)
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
/// Performs zero temporary disk writes and keeps decrypted memory bounded to ~1 MiB per connection.
pub fn open_readonly_with_wal(
    db_file: File,
    wal_file: Option<File>,
    wal_page_offsets: HashMap<u32, u64>,
    total_pages: u32,
    decrypt_page: Option<PageDecryptFn>,
) -> Result<Connection> {
    ensure!(total_pages >= 1, "database must contain at least 1 page");
    ensure_vfs_registered()?;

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
    let total_bytes = (state.total_pages as u64) * (PAGE_SIZE as u64);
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
        let page_num = (pos / (PAGE_SIZE as u64)) as u32;
        let in_page = (pos % (PAGE_SIZE as u64)) as usize;
        let to_copy = ((avail_end - pos) as usize).min(PAGE_SIZE - in_page);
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
    *p_size = (state.total_pages as i64) * (PAGE_SIZE as i64);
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

unsafe extern "C" fn io_sector_size(_p_file: *mut ffi::sqlite3_file) -> c_int {
    PAGE_SIZE as c_int
}

unsafe extern "C" fn io_device_characteristics(_p_file: *mut ffi::sqlite3_file) -> c_int {
    ffi::SQLITE_IOCAP_IMMUTABLE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_plaintext_wal_db_readonly_with_wal_overlay_and_rejects_writes() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "wx_vfs_test_{}",
            NEXT_VIRTUAL_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("sample.db");
        {
            let c = Connection::open(&db_path)?;
            c.execute_batch(
                "PRAGMA page_size = 4096;
                 PRAGMA journal_mode = WAL;
                 CREATE TABLE kv(k INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO kv VALUES (1, 'alpha'), (2, 'beta');",
            )?;
            // Checkpoint once, then add a WAL-only row while holding a second reader so it stays in -wal.
            let _ = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            let _reader = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let _tx_lock = _reader.prepare("SELECT count(*) FROM kv")?;
            c.execute("INSERT INTO kv VALUES (3, 'wal_row')", [])?;
            // Leave WAL un-checkpointed by reading WAL frames right now before dropping `c`.
            let wal_path = dir.join("sample.db-wal");
            let wal_bytes = std::fs::read(&wal_path)?;
            let mut offsets = HashMap::new();
            let mut total_pages = (std::fs::metadata(&db_path)?.len() / PAGE_SIZE as u64) as u32;
            let frame_sz = 24 + PAGE_SIZE;
            if wal_bytes.len() >= 32 + frame_sz {
                let n = (wal_bytes.len() - 32) / frame_sz;
                for i in 0..n {
                    let base = 32 + i * frame_sz;
                    let pgno = u32::from_be_bytes(wal_bytes[base..base + 4].try_into().unwrap());
                    let commit = u32::from_be_bytes(wal_bytes[base + 4..base + 8].try_into().unwrap());
                    if pgno > 0 {
                        offsets.insert(pgno - 1, (base + 24) as u64);
                    }
                    if commit > 0 {
                        total_pages = commit;
                    }
                }
            }
            let ro = open_readonly_with_wal(
                File::open(&db_path)?,
                Some(File::open(&wal_path)?),
                offsets,
                total_pages,
                None,
            )?;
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
}
