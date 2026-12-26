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

fn read_plaintext_page_size(db_file: &mut File) -> Result<usize> {
    let mut hdr = [0u8; 18];
    db_file.seek(SeekFrom::Start(0))?;
    db_file.read_exact(&mut hdr)?;
    parse_sqlite_page_size(&hdr).context("invalid plaintext SQLite database header")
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
    if pgno == 0 {
        return WalFrameCheck::ChecksumMismatch;
    }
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

/// Payload byte offset for a zero-based WAL frame index.
pub fn wal_page_offset(frame: usize, page_size: usize) -> u64 {
    (WAL_HEADER_SIZE + frame * (WAL_FRAME_HEADER_SIZE + page_size) + WAL_FRAME_HEADER_SIZE) as u64
}

#[derive(Debug, Clone, Copy)]
struct WalPosition {
    header: WalHeader,
    frames: usize,
    checksum: (u32, u32),
}

/// Position of the last complete transaction in an observed WAL generation.
#[derive(Debug, Clone, Copy, Default)]
pub struct WalCursor(Option<WalPosition>);

#[derive(Debug, Default)]
pub struct WalPoll {
    /// The previous generation was truncated or replaced. Apply before the first returned commit.
    pub reset: bool,
    /// A frame was only partially written; recheck it even if the file stamp has not changed.
    pub retry: bool,
}

/// Latest frame and consumer-specific payload for each 1-based page changed in a transaction.
#[derive(Debug)]
pub struct WalCommit<T> {
    pub db_pages: u32,
    pub pages: HashMap<u32, (usize, T)>,
}

impl WalCursor {
    pub fn has_generation(&self) -> bool {
        self.0.is_some()
    }

    pub fn reset(&mut self) -> bool {
        self.0.take().is_some()
    }

    /// Visit new commits in WAL order. The cursor advances only to a complete transaction and
    /// is unchanged on errors. `read_page` consumes the frame bytes already used for checksum
    /// validation, letting the real-time reader keep page versions without rereading a live WAL.
    pub fn poll<T>(
        &mut self,
        wal: &mut File,
        page_size: usize,
        mut read_page: impl FnMut(u32, &[u8]) -> Result<T>,
        mut visit: impl FnMut(&mut WalCommit<T>),
    ) -> Result<WalPoll> {
        let len = wal.metadata()?.len() as usize;
        if len < WAL_HEADER_SIZE {
            return Ok(WalPoll {
                reset: self.reset(),
                retry: false,
            });
        }
        let mut hdr = [0u8; WAL_HEADER_SIZE];
        wal.seek(SeekFrom::Start(0))?;
        match wal.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(WalPoll {
                    reset: false,
                    retry: true,
                });
            }
            Err(e) => return Err(e.into()),
        }
        let Some(header) = parse_wal_header(&hdr)? else {
            return Ok(WalPoll {
                reset: false,
                retry: true,
            });
        };
        ensure!(
            header.page_size == page_size,
            "WAL page_size ({}) does not match database page_size ({page_size})",
            header.page_size
        );

        let frame_size = WAL_FRAME_HEADER_SIZE + page_size;
        let total_frames = (len - WAL_HEADER_SIZE) / frame_size;
        let mut poll = WalPoll::default();
        let mut committed = match self.0 {
            Some(p) if p.header == header && p.frames <= total_frames => p,
            previous => {
                poll.reset = previous.is_some();
                WalPosition {
                    header,
                    frames: 0,
                    checksum: header.checksum,
                }
            }
        };

        if committed.frames < total_frames {
            wal.seek(SeekFrom::Start(
                wal_page_offset(committed.frames, page_size) - WAL_FRAME_HEADER_SIZE as u64,
            ))?;
            let mut wal = BufReader::with_capacity(WAL_SCAN_BUF_BYTES, wal);
            let mut frame = vec![0; frame_size];
            let mut checksum = committed.checksum;
            let mut commit = WalCommit {
                db_pages: 0,
                pages: HashMap::new(),
            };
            for i in committed.frames..total_frames {
                match wal.read_exact(&mut frame) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        poll.retry = true;
                        break;
                    }
                    Err(e) => return Err(e.into()),
                }
                let meta = match verify_wal_frame(&frame, &header, checksum) {
                    WalFrameCheck::Valid(meta) => meta,
                    WalFrameCheck::SaltMismatch => break,
                    WalFrameCheck::ChecksumMismatch => {
                        poll.retry = true;
                        break;
                    }
                };
                checksum = meta.checksum;
                let page = read_page(meta.pgno, &frame[WAL_FRAME_HEADER_SIZE..])?;
                commit.pages.insert(meta.pgno, (i, page));
                if meta.commit_size > 0 {
                    commit.db_pages = meta.commit_size;
                    visit(&mut commit);
                    commit.pages.clear();
                    committed.frames = i + 1;
                    committed.checksum = checksum;
                }
            }
        }
        self.0 = Some(committed);
        Ok(poll)
    }
}

/// Compact index of all committed frames, with no page payloads cached.
#[derive(Debug)]
pub struct CommittedWalIndex {
    pub cursor: WalCursor,
    pub committed_db_pages: Option<u32>,
    /// Latest committed `1-based pgno -> 0-based frame_idx`.
    pub page_frames: HashMap<u32, usize>,
}

impl CommittedWalIndex {
    /// Convert `1-based pgno -> frame_idx` into VFS's `0-based page_num -> byte_offset` map.
    pub fn to_vfs_offsets(&self, page_size: usize) -> HashMap<u32, u64> {
        self.page_frames
            .iter()
            .map(|(&pgno, &frame)| (pgno - 1, wal_page_offset(frame, page_size)))
            .collect()
    }

    /// Return the validated WAL header `(salt1, salt2)` for this generation.
    pub fn salts(&self) -> Option<([u8; 4], [u8; 4])> {
        self.cursor.0.map(|p| (p.header.salt1, p.header.salt2))
    }
}

/// Index the committed transactions in the current WAL generation.
pub fn scan_committed_wal(wal: &mut File, page_size: usize) -> Result<Option<CommittedWalIndex>> {
    let mut cursor = WalCursor::default();
    let mut committed_db_pages = None;
    let mut page_frames = HashMap::new();
    cursor.poll(
        wal,
        page_size,
        |_, _| Ok(()),
        |commit| {
            if committed_db_pages.is_some_and(|previous| commit.db_pages < previous) {
                page_frames.retain(|&pgno, _| pgno <= commit.db_pages);
            }
            committed_db_pages = Some(commit.db_pages);
            page_frames.extend(commit.pages.drain().filter_map(|(pgno, (frame, ()))| {
                (pgno <= commit.db_pages).then_some((pgno, frame))
            }));
        },
    )?;
    Ok(cursor.0.map(|_| CommittedWalIndex {
        cursor,
        committed_db_pages,
        page_frames,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DbFileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

fn db_file_stamp(file: &File) -> Result<DbFileStamp> {
    let meta = file.metadata()?;
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    Ok(DbFileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ino,
    })
}

struct OpenSpec {
    db_file: File,
    db_stamp: DbFileStamp,
    wal_file: Option<File>,
    /// Map of 0-based `page_num` -> byte offset of the `page_size`-byte page inside `wal_file`.
    wal_page_offsets: HashMap<u32, u64>,
    /// Validated WAL header `(salt1, salt2)` captured during `scan_committed_wal`.
    wal_salts: Option<([u8; 4], [u8; 4])>,
    page_size: usize,
    total_pages: u32,
    decrypt_page: Option<PageDecryptFn>,
}

struct FileState {
    db_file: File,
    db_stamp: DbFileStamp,
    wal_file: Option<File>,
    wal_page_offsets: HashMap<u32, u64>,
    wal_salts: Option<([u8; 4], [u8; 4])>,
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
            db_stamp: spec.db_stamp,
            wal_file: spec.wal_file,
            wal_page_offsets: spec.wal_page_offsets,
            wal_salts: spec.wal_salts,
            page_size: spec.page_size,
            lru_cap,
            total_pages: spec.total_pages,
            decrypt_page: spec.decrypt_page,
            cache: HashMap::with_capacity(lru_cap.min(64)),
            clock: 0,
        }
    }

    fn read_main_db_page(&mut self, page_num: u32) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; self.page_size];
        let off = (page_num as u64) * (self.page_size as u64);
        self.db_file.seek(SeekFrom::Start(off))?;
        self.db_file.read_exact(&mut buf)?;
        let current_stamp = db_file_stamp(&self.db_file)?;
        ensure!(
            current_stamp == self.db_stamp,
            "database file changed while reading page {page_num} (concurrent checkpoint)"
        );
        Ok(buf)
    }

    fn read_page(&mut self, page_num: u32) -> Result<&[u8]> {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if self.cache.contains_key(&page_num) {
            let entry = self.cache.get_mut(&page_num).expect("checked contains_key");
            entry.0 = tick;
            return Ok(entry.1.as_slice());
        }

        let raw = if let Some(&wal_off) = self.wal_page_offsets.get(&page_num) {
            if let Some(ref mut wf) = self.wal_file {
                let hdr_off = wal_off
                    .checked_sub(WAL_FRAME_HEADER_SIZE as u64)
                    .ok_or_else(|| anyhow::anyhow!("invalid WAL page offset {wal_off}"))?;
                let mut frame = vec![0u8; WAL_FRAME_HEADER_SIZE + self.page_size];
                wf.seek(SeekFrom::Start(hdr_off))?;
                wf.read_exact(&mut frame)?;
                let expected_pgno = page_num
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("WAL page number overflow"))?;
                let frame_pgno = u32::from_be_bytes(frame[0..4].try_into().unwrap());
                let frame_salt1: [u8; 4] = frame[8..12].try_into().unwrap();
                let frame_salt2: [u8; 4] = frame[12..16].try_into().unwrap();
                let Some((salt1, salt2)) = self.wal_salts else {
                    bail!("missing WAL salts while reading WAL frame for page {expected_pgno}");
                };
                ensure!(
                    frame_pgno == expected_pgno && frame_salt1 == salt1 && frame_salt2 == salt2,
                    "WAL frame header mismatch for page {expected_pgno} (concurrent checkpoint overwrite)"
                );
                frame.copy_within(WAL_FRAME_HEADER_SIZE.., 0);
                frame.truncate(self.page_size);
                frame
            } else {
                self.read_main_db_page(page_num)?
            }
        } else {
            self.read_main_db_page(page_num)?
        };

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

/// Open the latest committed view of an already-open `.db` and optional `-wal` pair without
/// creating any files. SQLCipher uses 4096-byte pages; plaintext uses its SQLite header size.
pub fn open_readonly_snapshot(
    mut db_file: File,
    mut wal_file: Option<File>,
    decrypt_page: Option<PageDecryptFn>,
) -> Result<Connection> {
    let db_stamp_before = db_file_stamp(&db_file)?;
    let page_size = if decrypt_page.is_some() {
        PAGE_SIZE
    } else {
        read_plaintext_page_size(&mut db_file)?
    };
    let len = db_stamp_before.len;
    ensure!(
        len >= page_size as u64 && len.is_multiple_of(page_size as u64),
        "invalid database length {len} for page size {page_size}"
    );
    let main_pages = u32::try_from(len / page_size as u64)?;
    let (total_pages, wal_page_offsets, wal_salts) = if let Some(wal) = wal_file.as_mut() {
        match scan_committed_wal(wal, page_size)? {
            Some(idx) => (
                idx.committed_db_pages.unwrap_or(main_pages),
                idx.to_vfs_offsets(page_size),
                idx.salts(),
            ),
            None => (main_pages, HashMap::new(), None),
        }
    } else {
        (main_pages, HashMap::new(), None)
    };
    let db_stamp = db_file_stamp(&db_file)?;
    ensure!(
        db_stamp == db_stamp_before,
        "database file changed during snapshot open (concurrent checkpoint)"
    );
    open_readonly_with_wal(OpenSpec {
        db_file,
        db_stamp,
        wal_file,
        wal_page_offsets,
        wal_salts,
        page_size,
        total_pages,
        decrypt_page,
    })
}

fn open_readonly_with_wal(spec: OpenSpec) -> Result<Connection> {
    ensure_vfs_registered()?;

    let id = NEXT_VIRTUAL_ID.fetch_add(1, Ordering::Relaxed);
    let virtual_name = format!("wxdb-ro://{id}");
    {
        let mut map = pending_opens()
            .lock()
            .map_err(|_| anyhow::anyhow!("pending VFS opens mutex poisoned"))?;
        map.insert(virtual_name.clone(), spec);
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
            let ro =
                open_readonly_snapshot(File::open(&db_path)?, Some(File::open(wal_path)?), None)?;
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

    #[test]
    fn wal_cursor_preserves_each_commit_and_resets_after_checkpoint() -> Result<()> {
        for page_size in [512, 4096, 65536] {
            let dir = std::env::temp_dir()
                .join(format!("wx_vfs_cursor_{}_{page_size}", std::process::id()));
            std::fs::create_dir(&dir)?;
            let result = test_commit_views(&dir, page_size);
            std::fs::remove_dir_all(&dir)?;
            result?;
        }
        Ok(())
    }

    fn test_commit_views(dir: &std::path::Path, page_size: usize) -> Result<()> {
        let db_path = dir.join("messages.db");
        let wal_path = dir.join("messages.db-wal");
        let writer = Connection::open(&db_path)?;
        writer.execute_batch(&format!(
            "PRAGMA page_size = {page_size};
             PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE messages (text TEXT NOT NULL);"
        ))?;
        writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        writer.execute("INSERT INTO messages VALUES ('original')", [])?;
        writer.execute("UPDATE messages SET text = 'recalled'", [])?;

        let mut wal = File::open(&wal_path)?;
        let mut cursor = WalCursor::default();
        let mut commits = Vec::new();
        assert!(
            !cursor
                .poll(
                    &mut wal,
                    page_size,
                    |_, _| Ok(()),
                    |commit| {
                        commits.push((commit.db_pages, std::mem::take(&mut commit.pages)));
                    }
                )?
                .reset
        );
        assert_eq!(commits.len(), 2);

        let wal_salts = cursor.0.map(|p| (p.header.salt1, p.header.salt2));
        let mut offsets = HashMap::new();
        for ((total_pages, changes), expected) in commits.into_iter().zip(["original", "recalled"])
        {
            offsets.extend(
                changes
                    .into_iter()
                    .map(|(pgno, (frame, ()))| (pgno - 1, wal_page_offset(frame, page_size))),
            );
            let db_file = File::open(&db_path)?;
            let db_stamp = db_file_stamp(&db_file)?;
            let reader = open_readonly_with_wal(OpenSpec {
                db_file,
                db_stamp,
                wal_file: Some(File::open(&wal_path)?),
                wal_page_offsets: offsets.clone(),
                wal_salts,
                page_size,
                total_pages,
                decrypt_page: None,
            })?;
            let text: String =
                reader.query_row("SELECT text FROM messages", [], |row| row.get(0))?;
            assert_eq!(text, expected);
        }
        cursor.poll(
            &mut wal,
            page_size,
            |_, _| Ok(()),
            |_| panic!("replayed commit"),
        )?;

        writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        writer.execute("UPDATE messages SET text = 'next generation'", [])?;
        let mut new_commits = 0;
        let poll = cursor.poll(&mut wal, page_size, |_, _| Ok(()), |_| new_commits += 1)?;
        assert!(poll.reset);
        assert!(!poll.retry);
        assert_eq!(new_commits, 1);

        // A short final frame cannot advance the cursor. Fill in the bytes and ensure the
        // second pass resumes after the last commit rather than replaying the whole WAL.
        writer.execute("UPDATE messages SET text = 'complete'", [])?;
        let complete_wal = std::fs::read(&wal_path)?;
        let copy = dir.join("partial.wal");
        std::fs::write(&copy, &complete_wal[..complete_wal.len() - 1])?;
        let mut partial = File::open(&copy)?;
        let mut count = 0;
        cursor.poll(&mut partial, page_size, |_, _| Ok(()), |_| count += 1)?;
        assert_eq!(count, 0);
        std::fs::write(&copy, &complete_wal)?;
        cursor.poll(&mut partial, page_size, |_, _| Ok(()), |_| count += 1)?;
        assert_eq!(count, 1);
        Ok(())
    }

    #[test]
    fn wal_frame_salt_mismatch_returns_ioerr_read() -> Result<()> {
        use std::io::Write as _;

        let dir = std::env::temp_dir().join(format!(
            "wx_vfs_salt_mismatch_{}",
            NEXT_VIRTUAL_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("sample.db");
        let wal_path = dir.join("sample.db-wal");

        let res: Result<()> = (|| {
            let writer = Connection::open(&db_path)?;
            writer.execute_batch(
                "PRAGMA page_size = 4096;
                 PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE kv(k INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO kv VALUES (1, 'base');",
            )?;
            writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            writer.execute("INSERT INTO kv VALUES (2, 'in_wal')", [])?;

            let ro =
                open_readonly_snapshot(File::open(&db_path)?, Some(File::open(&wal_path)?), None)?;

            // Simulate a concurrent RESTART checkpoint overwriting frame 0's salt bytes in -wal
            // before SQLite lazily reads the data page from the VFS.
            let mut wf = std::fs::OpenOptions::new().write(true).open(&wal_path)?;
            wf.seek(SeekFrom::Start((WAL_HEADER_SIZE + 8) as u64))?;
            wf.write_all(&[0xde, 0xad, 0xbe, 0xef])?;
            wf.flush()?;

            let err = ro
                .query_row("SELECT v FROM kv WHERE k = 2", [], |r| r.get::<_, String>(0))
                .expect_err("overwritten WAL frame salt must fail with SQLITE_IOERR_READ");
            match err {
                rusqlite::Error::SqliteFailure(ffi_err, _) => {
                    assert_eq!(ffi_err.extended_code, ffi::SQLITE_IOERR_READ);
                }
                other => bail!("expected SqliteFailure(SQLITE_IOERR_READ), got {other:?}"),
            }
            Ok(())
        })();

        let _ = std::fs::remove_dir_all(&dir);
        res
    }

    #[test]
    fn main_db_concurrent_checkpoint_returns_ioerr_read() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "wx_vfs_db_checkpoint_{}",
            NEXT_VIRTUAL_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("sample.db");
        let wal_path = dir.join("sample.db-wal");

        let res: Result<()> = (|| {
            let writer = Connection::open(&db_path)?;
            writer.execute_batch(
                "PRAGMA page_size = 4096;
                 PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE kv(k INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO kv VALUES (1, 'base');",
            )?;
            writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;

            let ro =
                open_readonly_snapshot(File::open(&db_path)?, Some(File::open(&wal_path)?), None)?;
            // Prime only sqlite_master (page 0); table `kv`'s data page remains uncached in main .db.
            let _: i64 =
                ro.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;

            // Wait past coarse filesystem mtime ticks (e.g. Linux ext4 1-4ms jiffies), then run an
            // in-place PASSIVE checkpoint that mutates the main .db file without changing WAL salts.
            std::thread::sleep(Duration::from_millis(25));
            writer.execute("UPDATE kv SET v = 'checkpointed' WHERE k = 1", [])?;
            writer.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;

            let err = ro
                .query_row("SELECT v FROM kv WHERE k = 1", [], |r| r.get::<_, String>(0))
                .expect_err("concurrent main .db checkpoint must fail with SQLITE_IOERR_READ");
            match err {
                rusqlite::Error::SqliteFailure(ffi_err, _) => {
                    assert_eq!(ffi_err.extended_code, ffi::SQLITE_IOERR_READ);
                }
                other => bail!("expected SqliteFailure(SQLITE_IOERR_READ), got {other:?}"),
            }
            Ok(())
        })();

        let _ = std::fs::remove_dir_all(&dir);
        res
    }
}
