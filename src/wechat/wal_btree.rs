//! Pure-Rust, zero-temp-file, on-demand SQLCipher 4.x / plaintext SQLite page reader,
//! commit-ordered WAL tailer, and SQLite3 table B-tree parser.
//!
//! Designed for sub-second real-time WeChat capture:
//! - Never copies `.db`/`.db-wal` to disk and never writes plaintext database files.
//! - Derives each shard's PBKDF2-HMAC-SHA512 key once per 16-byte salt.
//! - Reads only newly appended WAL frames on each poll, yielding commits in exact transaction order
//!   so even a sub-second send-then-recall burst exposes the original message before the recall.
//! - Parses SQLite table B-tree interior/leaf/overflow pages strictly in memory.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Instant, UNIX_EPOCH},
};

use anyhow::{bail, ensure, Context, Result};

use crate::wechat::crypto::{decrypt_page, DerivedKeyCache, PAGE_SIZE, SALT_SIZE};

const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
const WAL_HEADER_SIZE: usize = 32;
const WAL_FRAME_HEADER_SIZE: usize = 24;
const WAL_FRAME_SIZE: usize = WAL_FRAME_HEADER_SIZE + PAGE_SIZE;
const WAL_READ_BUF_BYTES: usize = 64 * 1024;
const PAGE_CACHE_CAPACITY: usize = 256;
const IDLE_REUSE_PEEK_MS: u128 = 2_000;
const MAX_OVERFLOW_HOPS: usize = 4096;
const MAX_BTREE_DEPTH: usize = 32;

/// Decoded SQLite column value from a table B-tree leaf cell.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Int(i64),
    Float(f64),
    Blob(Vec<u8>),
    Text(String),
}

impl SqlValue {
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            SqlValue::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            SqlValue::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            SqlValue::Blob(b) => Some(b.as_slice()),
            SqlValue::Text(s) => Some(s.as_bytes()),
            _ => None,
        }
    }
}

/// One decoded row from a SQLite table B-tree leaf page.
#[derive(Debug, Clone)]
pub struct TableRow {
    pub rowid: i64,
    pub values: Vec<SqlValue>,
}

impl TableRow {
    pub fn get(&self, col_idx: Option<usize>) -> Option<&SqlValue> {
        col_idx.and_then(|i| self.values.get(i))
    }
}

/// Parsed schema entry from `sqlite_master`.
#[derive(Debug, Clone)]
pub struct TableSchema {
    pub name: String,
    pub rootpage: u32,
    pub columns: Vec<String>,
    pub rowid_alias_col: Option<usize>,
}

impl TableSchema {
    pub fn col_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
    }
}

/// One committed transaction slice observed in `-wal`, in commit order.
#[derive(Debug, Clone)]
pub struct WalCommit {
    /// 1-based page numbers modified in this committed transaction.
    pub changed_pages: BTreeSet<u32>,
    /// True if a WAL salt reset / checkpoint occurred immediately before or during this poll.
    pub checkpoint_reset: bool,
    /// Decrypted `(frame_idx, page)` overlays valid at the end of this commit.
    pages: HashMap<u32, (usize, Arc<[u8; PAGE_SIZE]>)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FileStamp {
    mtime_ns: u128,
    size: u64,
    ino: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let md = std::fs::metadata(path).ok()?;
    let mtime_ns = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        md.ino()
    };
    #[cfg(not(unix))]
    let ino = 0u64;
    Some(FileStamp {
        mtime_ns,
        size: md.len(),
        ino,
    })
}

#[derive(Debug, Clone, Copy)]
enum DbCrypto {
    Plaintext,
    SqlCipher4 {
        enc_key: [u8; 32],
        mac_key: [u8; 32],
    },
}

/// On-demand, zero-disk-write reader for a single SQLCipher 4.x (or plaintext) `.db` + `-wal` pair.
pub struct WalDbReader {
    db_path: PathBuf,
    wal_path: PathBuf,
    db_file: File,
    db_ino: u64,
    wal_file: Option<(u64, File)>,
    crypto: DbCrypto,
    usable_size: usize,
    db_stamp: Option<FileStamp>,
    wal_stamp: Option<FileStamp>,
    last_idle_peek: Instant,
    wal_salt: Option<([u8; 4], [u8; 4])>,
    wal_big_endian_cksum: bool,
    last_frame_cksum: (u32, u32),
    last_committed_frame: usize,
    /// Compact index of latest committed WAL frames (`1-based pgno -> 0-based frame_idx`).
    /// Keeps memory tiny (8B/page) instead of caching every 4 KiB WAL page in RAM.
    wal_frame_index: HashMap<u32, usize>,
    /// Unified bounded LRU cache for decrypted pages (covering both WAL & base `.db`, <= 1 MiB).
    page_cache: HashMap<u32, (u64, Arc<[u8; PAGE_SIZE]>)>,
    page_cache_clock: u64,
    /// Cached `sqlite_master` table schemas keyed by table name.
    schemas: HashMap<String, TableSchema>,
    /// All 1-based page numbers belonging to the `sqlite_master` B-tree (root page 1 plus
    /// any interior/leaf pages) so multi-page schema updates are always detected.
    master_pages: BTreeSet<u32>,
    /// Interned table names so `page_to_table` stores compact `u32` IDs instead of heap `String`s.
    table_names: Vec<String>,
    table_ids: HashMap<String, u32>,
    /// Ownership map from 1-based page number -> interned table ID.
    page_to_table: HashMap<u32, u32>,
    /// `None` skips building `page_to_table` entirely (for one-shot readers);
    /// `Some([])` tracks all tables; `Some(prefixes)` tracks tables matching those prefixes.
    tracked_prefixes: Option<Vec<String>>,
}

impl WalDbReader {
    /// Open `db_path` for read-only on-demand page decryption, loading `sqlite_master`
    /// and any currently committed WAL frames strictly in memory.
    ///
    /// Pass `tracked_prefixes = None` for one-shot reads that never call `poll_commits()` /
    /// `table_for_page()`, avoiding interior B-tree traversal on open.
    pub fn open(
        db_path: impl Into<PathBuf>,
        raw_key: &[u8; 32],
        key_cache: &mut DerivedKeyCache,
        tracked_prefixes: Option<&[&str]>,
    ) -> Result<Self> {
        let db_path = db_path.into();
        let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
        let mut f = File::open(&db_path)
            .with_context(|| format!("failed to open {}", db_path.display()))?;
        let mut page0 = [0u8; PAGE_SIZE];
        f.read_exact(&mut page0)
            .with_context(|| format!("failed to read page 0 of {}", db_path.display()))?;

        let (crypto, plain0) = if &page0[..16] == SQLITE_HEADER {
            (DbCrypto::Plaintext, page0)
        } else {
            let salt: [u8; SALT_SIZE] = page0[..SALT_SIZE].try_into().expect("16B salt");
            let (enc_key, mac_key) = key_cache.get_or_derive(raw_key, &salt);
            let dec0 = decrypt_page(&enc_key, &mac_key, 0, &page0)
                .with_context(|| format!("failed to decrypt page 0 of {}", db_path.display()))?;
            ensure!(
                &dec0[..16] == SQLITE_HEADER,
                "decrypted page 0 of {} is not a valid SQLite header",
                db_path.display()
            );
            (DbCrypto::SqlCipher4 { enc_key, mac_key }, dec0)
        };

        let raw_ps = u16::from_be_bytes([plain0[16], plain0[17]]);
        let page_size = if raw_ps == 1 { 65536 } else { raw_ps as usize };
        ensure!(
            page_size == PAGE_SIZE,
            "unsupported SQLite page_size={page_size} in {} (expected {PAGE_SIZE})",
            db_path.display()
        );
        let reserved = plain0[20] as usize;
        ensure!(
            reserved < PAGE_SIZE - 100,
            "invalid SQLite reserved space {reserved} in {}",
            db_path.display()
        );
        let usable_size = PAGE_SIZE - reserved;

        let init_db_stamp = file_stamp(&db_path);
        let mut reader = Self {
            db_ino: init_db_stamp.map(|s| s.ino).unwrap_or(0),
            db_stamp: init_db_stamp,
            wal_stamp: None,
            last_idle_peek: Instant::now(),
            db_path,
            wal_path,
            db_file: f,
            wal_file: None,
            crypto,
            usable_size,
            wal_salt: None,
            wal_big_endian_cksum: false,
            last_frame_cksum: (0, 0),
            last_committed_frame: 0,
            wal_frame_index: HashMap::new(),
            page_cache: HashMap::new(),
            page_cache_clock: 0,
            schemas: HashMap::new(),
            master_pages: BTreeSet::from([1]),
            table_names: Vec::new(),
            table_ids: HashMap::new(),
            page_to_table: HashMap::new(),
            tracked_prefixes: tracked_prefixes
                .map(|ps| ps.iter().map(|s| (*s).to_string()).collect()),
        };
        reader.insert_page_cache(1, Arc::new(plain0));
        // Index existing WAL frames without decrypting historical pages (lazy on-demand decrypt).
        reader.catch_up_initial_wal()?;
        // If page 1 has a committed WAL frame, drop the base page 1 from cache so WAL wins.
        if reader.wal_frame_index.contains_key(&1) {
            reader.page_cache.remove(&1);
        }
        reader.reload_schemas()?;
        reader.rebuild_tracked_page_map()?;
        Ok(reader)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn schemas(&self) -> &HashMap<String, TableSchema> {
        &self.schemas
    }

    pub fn schema(&self, name: &str) -> Option<&TableSchema> {
        self.schemas.get(name)
    }

    pub fn table_for_page(&self, pgno: u32) -> Option<&str> {
        self.page_to_table
            .get(&pgno)
            .and_then(|&id| self.table_names.get(id as usize).map(String::as_str))
    }

    pub fn is_master_page(&self, pgno: u32) -> bool {
        self.master_pages.contains(&pgno)
    }

    fn intern_table(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.table_ids.get(name) {
            return id;
        }
        let id = self.table_names.len() as u32;
        self.table_names.push(name.to_string());
        self.table_ids.insert(name.to_string(), id);
        id
    }

    /// Apply a `WalCommit`'s page snapshot onto the active WAL index & bounded cache and update
    /// table/page ownership maps for any modified `sqlite_master` or interior B-tree pages.
    pub fn apply_commit(&mut self, commit: &WalCommit) -> Result<()> {
        if commit.checkpoint_reset {
            self.wal_frame_index.clear();
            self.page_cache.clear();
            self.page_cache_clock = 0;
        }
        for (&pgno, (frame_idx, page)) in &commit.pages {
            self.wal_frame_index.insert(pgno, *frame_idx);
            self.insert_page_cache(pgno, Arc::clone(page));
        }
        let master_touched = commit.checkpoint_reset
            || commit
                .changed_pages
                .iter()
                .any(|p| self.master_pages.contains(p));
        if master_touched {
            if let Err(err) = self
                .reload_schemas()
                .and_then(|_| self.rebuild_tracked_page_map())
            {
                // Transient torn base `.db` page during concurrent WeChat checkpoint: invalidate
                // stamps so the next poll retries cleanly with a checkpoint reset.
                self.db_stamp = None;
                self.wal_stamp = None;
                self.reset_wal_cursor();
                return Err(err);
            }
            return Ok(());
        }
        if self.tracked_prefixes.is_none() {
            return Ok(());
        }
        // Propagate page_to_table across all modified interior B-tree pages (handling freelist
        // page numbers and multi-level splits within a single commit via a worklist).
        let mut queue: VecDeque<u32> = commit
            .changed_pages
            .iter()
            .copied()
            .filter(|p| self.page_to_table.contains_key(p))
            .collect();
        let mut visited: BTreeSet<u32> = BTreeSet::new();
        while let Some(pgno) = queue.pop_front() {
            if !visited.insert(pgno) {
                continue;
            }
            let Some(&table_id) = self.page_to_table.get(&pgno) else {
                continue;
            };
            if let Ok(page) = self.read_page(pgno) {
                let hdr_off = if pgno == 1 { 100 } else { 0 };
                if page[hdr_off] == 0x05 {
                    for child in parse_interior_children(&page, hdr_off) {
                        self.page_to_table.insert(child, table_id);
                        if commit.changed_pages.contains(&child) {
                            queue.push_back(child);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Check `-wal` (and `.db` checkpoint) for newly committed transactions since the last poll.
    /// Returns commits in exact transaction order WITHOUT mutating `wal_frame_index` yet — call
    /// `apply_commit(&commit)` in order so each transaction can be inspected before the next
    /// commit overwrites the same page.
    pub fn poll_commits(&mut self) -> Result<Vec<WalCommit>> {
        let cur_db = file_stamp(&self.db_path);
        let cur_wal = file_stamp(&self.wal_path);
        if cur_wal == self.wal_stamp && cur_db == self.db_stamp {
            // Guard against SQLite same-size WAL reuse (PASSIVE/RESTART checkpoint) occurring
            // within the same filesystem mtime tick: peek 32B WAL header + 24B next frame header
            // via the kept-open WAL handle at most once every 2s while idle.
            let mut reuse_detected = false;
            if self.last_idle_peek.elapsed().as_millis() >= IDLE_REUSE_PEEK_MS {
                self.last_idle_peek = Instant::now();
                if let Some(ws) = cur_wal {
                    if ws.size >= WAL_HEADER_SIZE as u64 {
                        let expected_salt = self.wal_salt;
                        let next_pos = (WAL_HEADER_SIZE
                            + self.last_committed_frame * WAL_FRAME_SIZE)
                            as u64;
                        if let Some(wf) = self.ensure_wal_file(ws.ino) {
                            let mut hdr = [0u8; WAL_HEADER_SIZE];
                            if wf.seek(SeekFrom::Start(0)).is_ok()
                                && wf.read_exact(&mut hdr).is_ok()
                            {
                                let s1: [u8; 4] = hdr[16..20].try_into().unwrap();
                                let s2: [u8; 4] = hdr[20..24].try_into().unwrap();
                                if expected_salt != Some((s1, s2)) {
                                    reuse_detected = true;
                                } else if next_pos + WAL_FRAME_HEADER_SIZE as u64 <= ws.size
                                    && wf.seek(SeekFrom::Start(next_pos)).is_ok()
                                {
                                    let mut fh = [0u8; WAL_FRAME_HEADER_SIZE];
                                    if wf.read_exact(&mut fh).is_ok()
                                        && fh[8..12] == s1
                                        && fh[12..16] == s2
                                    {
                                        reuse_detected = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !reuse_detected {
                return Ok(Vec::new());
            }
        }

        let db_changed = cur_db != self.db_stamp;
        if let Some(ds) = cur_db {
            if ds.ino != self.db_ino {
                if let Ok(nf) = File::open(&self.db_path) {
                    self.db_file = nf;
                    self.db_ino = ds.ino;
                }
            }
        }
        self.db_stamp = cur_db;
        self.wal_stamp = cur_wal;
        self.last_idle_peek = Instant::now();

        let Some(ws) = cur_wal else {
            // WAL removed after checkpoint.
            let was_active = self.wal_salt.is_some() || self.last_committed_frame > 0;
            self.wal_file = None;
            self.reset_wal_cursor();
            if was_active || db_changed {
                return Ok(vec![WalCommit {
                    changed_pages: BTreeSet::new(),
                    checkpoint_reset: true,
                    pages: HashMap::new(),
                }]);
            }
            return Ok(Vec::new());
        };

        if ws.size < WAL_HEADER_SIZE as u64 {
            let was_active = self.wal_salt.is_some() || self.last_committed_frame > 0;
            self.reset_wal_cursor();
            if was_active || db_changed {
                return Ok(vec![WalCommit {
                    changed_pages: BTreeSet::new(),
                    checkpoint_reset: true,
                    pages: HashMap::new(),
                }]);
            }
            return Ok(Vec::new());
        }

        let mut hdr = [0u8; WAL_HEADER_SIZE];
        {
            let Some(wf) = self.ensure_wal_file(ws.ino) else {
                return Ok(Vec::new());
            };
            if wf.seek(SeekFrom::Start(0)).is_err() || wf.read_exact(&mut hdr).is_err() {
                return Ok(Vec::new());
            }
        }
        let magic = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
        let big_endian_cksum = match magic {
            0x377f_0682 => false,
            0x377f_0683 => true,
            _ => return Ok(Vec::new()),
        };
        let hdr_cksum = wal_checksum(&hdr[..24], (0, 0), big_endian_cksum);
        let stored_hdr_cksum = (
            u32::from_be_bytes(hdr[24..28].try_into().unwrap()),
            u32::from_be_bytes(hdr[28..32].try_into().unwrap()),
        );
        if hdr_cksum != stored_hdr_cksum {
            // WAL header is mid-reset by writer; retry next tick.
            self.wal_stamp = None;
            return Ok(Vec::new());
        }

        let salt1: [u8; 4] = hdr[16..20].try_into().unwrap();
        let salt2: [u8; 4] = hdr[20..24].try_into().unwrap();
        let new_salt = (salt1, salt2);

        let mut checkpoint_reset = false;
        let total_frames = ((ws.size as usize) - WAL_HEADER_SIZE) / WAL_FRAME_SIZE;
        if self.wal_salt != Some(new_salt) || total_frames < self.last_committed_frame {
            checkpoint_reset = self.wal_salt.is_some() || db_changed;
            self.wal_salt = Some(new_salt);
            self.wal_big_endian_cksum = big_endian_cksum;
            self.last_frame_cksum = hdr_cksum;
            self.last_committed_frame = 0;
        }

        if total_frames <= self.last_committed_frame {
            if checkpoint_reset {
                return Ok(vec![WalCommit {
                    changed_pages: BTreeSet::new(),
                    checkpoint_reset: true,
                    pages: HashMap::new(),
                }]);
            }
            return Ok(Vec::new());
        }

        let start_frame = self.last_committed_frame;
        let seek_pos = (WAL_HEADER_SIZE + start_frame * WAL_FRAME_SIZE) as u64;
        let crypto = self.crypto;

        let mut commits: Vec<WalCommit> = Vec::new();
        let mut pending_pages: HashMap<u32, (usize, Arc<[u8; PAGE_SIZE]>)> = HashMap::new();
        let mut pending_changed: BTreeSet<u32> = BTreeSet::new();
        let mut running_cksum = self.last_frame_cksum;
        let mut committed_frame = start_frame;
        let mut committed_cksum = running_cksum;
        let mut first_commit_carries_reset = checkpoint_reset;
        let mut clear_stamp_for_retry = false;

        let mut frame_buf = vec![0u8; WAL_FRAME_SIZE];
        if let Some(wf) = self.ensure_wal_file(ws.ino) {
            if wf.seek(SeekFrom::Start(seek_pos)).is_err() {
                return Ok(Vec::new());
            }
            let mut buffered = BufReader::with_capacity(WAL_READ_BUF_BYTES, wf);
            for frame_idx in start_frame..total_frames {
                if buffered.read_exact(&mut frame_buf).is_err() {
                    clear_stamp_for_retry = true;
                    break;
                }
                let frame_salt1 = &frame_buf[8..12];
                let frame_salt2 = &frame_buf[12..16];
                if frame_salt1 != salt1 || frame_salt2 != salt2 {
                    break;
                }

                let pgno = u32::from_be_bytes(frame_buf[0..4].try_into().unwrap());
                let commit_size = u32::from_be_bytes(frame_buf[4..8].try_into().unwrap());
                let stored_s0 = u32::from_be_bytes(frame_buf[16..20].try_into().unwrap());
                let stored_s1 = u32::from_be_bytes(frame_buf[20..24].try_into().unwrap());

                let cksum_after_hdr =
                    wal_checksum(&frame_buf[0..8], running_cksum, big_endian_cksum);
                let cksum_after_page = wal_checksum(
                    &frame_buf[WAL_FRAME_HEADER_SIZE..WAL_FRAME_SIZE],
                    cksum_after_hdr,
                    big_endian_cksum,
                );
                if cksum_after_page != (stored_s0, stored_s1) {
                    clear_stamp_for_retry = true;
                    break;
                }
                running_cksum = cksum_after_page;

                if pgno == 0 {
                    continue;
                }
                let raw_page: &[u8; PAGE_SIZE] = frame_buf[WAL_FRAME_HEADER_SIZE..WAL_FRAME_SIZE]
                    .try_into()
                    .unwrap();
                let plain = match decrypt_with_crypto(crypto, pgno - 1, raw_page) {
                    Ok(p) => Arc::new(p),
                    Err(_) => {
                        clear_stamp_for_retry = true;
                        break;
                    }
                };
                pending_pages.insert(pgno, (frame_idx, plain));
                pending_changed.insert(pgno);

                if commit_size > 0 {
                    committed_frame = frame_idx + 1;
                    committed_cksum = running_cksum;
                    commits.push(WalCommit {
                        changed_pages: std::mem::take(&mut pending_changed),
                        checkpoint_reset: first_commit_carries_reset,
                        pages: std::mem::take(&mut pending_pages),
                    });
                    first_commit_carries_reset = false;
                }
            }
        }

        if clear_stamp_for_retry {
            self.wal_stamp = None;
        }
        self.last_committed_frame = committed_frame;
        self.last_frame_cksum = committed_cksum;

        if commits.is_empty() && checkpoint_reset {
            commits.push(WalCommit {
                changed_pages: BTreeSet::new(),
                checkpoint_reset: true,
                pages: HashMap::new(),
            });
        }

        Ok(commits)
    }

    /// Read a single 1-based page from the bounded cache, on-demand from the latest committed WAL
    /// frame, or on-demand from the kept-open base `.db` file.
    pub fn read_page(&mut self, pgno: u32) -> Result<Arc<[u8; PAGE_SIZE]>> {
        ensure!(pgno >= 1, "SQLite page numbers are 1-based");
        if let Some((tick, p)) = self.page_cache.get_mut(&pgno) {
            self.page_cache_clock = self.page_cache_clock.wrapping_add(1);
            *tick = self.page_cache_clock;
            return Ok(Arc::clone(p));
        }

        let crypto = self.crypto;
        if let Some(&frame_idx) = self.wal_frame_index.get(&pgno) {
            let offset = (WAL_HEADER_SIZE + frame_idx * WAL_FRAME_SIZE + WAL_FRAME_HEADER_SIZE)
                as u64;
            let ino = self.wal_stamp.map(|s| s.ino).unwrap_or(0);
            if let Some(wf) = self.ensure_wal_file(ino) {
                let mut raw = [0u8; PAGE_SIZE];
                if wf.seek(SeekFrom::Start(offset)).is_ok() && wf.read_exact(&mut raw).is_ok() {
                    if let Ok(dec) = decrypt_with_crypto(crypto, pgno - 1, &raw) {
                        let plain = Arc::new(dec);
                        self.insert_page_cache(pgno, Arc::clone(&plain));
                        return Ok(plain);
                    }
                }
            }
        }

        let offset = (pgno as u64 - 1) * (PAGE_SIZE as u64);
        self.db_file.seek(SeekFrom::Start(offset))?;
        let mut raw = [0u8; PAGE_SIZE];
        self.db_file
            .read_exact(&mut raw)
            .with_context(|| format!("failed to read page {pgno} of {}", self.db_path.display()))?;
        let plain = Arc::new(decrypt_with_crypto(crypto, pgno - 1, &raw)?);
        self.insert_page_cache(pgno, Arc::clone(&plain));
        Ok(plain)
    }

    /// Parse all rows stored on a single table B-tree leaf page (`0x0d`).
    /// Returns an empty vec if `pgno` is not a table leaf page (e.g. interior/index/overflow page).
    pub fn read_leaf_page_rows(
        &mut self,
        pgno: u32,
        schema: &TableSchema,
    ) -> Result<Vec<TableRow>> {
        let page = self.read_page(pgno)?;
        let hdr_off = if pgno == 1 { 100 } else { 0 };
        if page[hdr_off] != 0x0d {
            return Ok(Vec::new());
        }
        let cell_count = u16::from_be_bytes([page[hdr_off + 3], page[hdr_off + 4]]) as usize;
        let ptr_base = hdr_off + 8;
        let mut rows = Vec::with_capacity(cell_count);
        for i in 0..cell_count {
            let p_off = ptr_base + i * 2;
            if p_off + 2 > self.usable_size {
                break;
            }
            let cell_off = u16::from_be_bytes([page[p_off], page[p_off + 1]]) as usize;
            if cell_off >= self.usable_size {
                continue;
            }
            if let Ok(row) = self.decode_leaf_cell(&page, cell_off, schema.rowid_alias_col) {
                rows.push(row);
            }
        }
        Ok(rows)
    }

    /// Traverse only the rightmost path of `table`'s B-tree and return rows from its rightmost
    /// leaf page (O(tree height) = 1–3 page reads regardless of table size).
    pub fn read_rightmost_leaf_rows(&mut self, table: &str) -> Result<Vec<TableRow>> {
        let Some(schema) = self.schemas.get(table).cloned() else {
            return Ok(Vec::new());
        };
        let mut pgno = schema.rootpage;
        for _ in 0..MAX_BTREE_DEPTH {
            let page = self.read_page(pgno)?;
            let hdr_off = if pgno == 1 { 100 } else { 0 };
            match page[hdr_off] {
                0x0d => return self.read_leaf_page_rows(pgno, &schema),
                0x05 => {
                    let right =
                        u32::from_be_bytes(page[hdr_off + 8..hdr_off + 12].try_into().unwrap());
                    if right == 0 || right == pgno {
                        break;
                    }
                    pgno = right;
                }
                _ => break,
            }
        }
        Ok(Vec::new())
    }

    /// Key-pruned B-tree range scan returning all rows in `table` with `rowid > min_rowid_exclusive`,
    /// reading ONLY the leaf pages that can contain newer rows (even if a burst split multiple leaves
    /// right before a WAL checkpoint).
    pub fn read_rows_after_rowid(
        &mut self,
        table: &str,
        min_rowid_exclusive: i64,
    ) -> Result<Vec<TableRow>> {
        let Some(schema) = self.schemas.get(table).cloned() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        let mut stack = vec![(schema.rootpage, 0usize)];
        while let Some((pgno, depth)) = stack.pop() {
            if depth >= MAX_BTREE_DEPTH || pgno == 0 {
                continue;
            }
            let page = self.read_page(pgno)?;
            let hdr_off = if pgno == 1 { 100 } else { 0 };
            match page[hdr_off] {
                0x0d => {
                    for row in self.read_leaf_page_rows(pgno, &schema)? {
                        if row.rowid > min_rowid_exclusive {
                            out.push(row);
                        }
                    }
                }
                0x05 => {
                    let (entries, right_most) =
                        parse_interior_entries(&page, hdr_off, self.usable_size);
                    // Push rightmost first so smaller rowids are popped first (ascending order).
                    if right_most > 0 {
                        stack.push((right_most, depth + 1));
                    }
                    for (left_child, sep_key) in entries.into_iter().rev() {
                        // Left child holds rowid <= sep_key; only descend if sep_key > min_rowid_exclusive.
                        if sep_key > min_rowid_exclusive && left_child > 0 {
                            stack.push((left_child, depth + 1));
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }

    /// Full table scan using pure-Rust B-tree traversal (intended for small metadata tables like
    /// `sqlite_master`, `Name2Id`, `dir2id`, `contact`, `SessionTable`).
    pub fn read_table_rows(&mut self, table: &str) -> Result<Vec<TableRow>> {
        let Some(schema) = self.schemas.get(table).cloned() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        let mut stack = vec![(schema.rootpage, 0usize)];
        while let Some((pgno, depth)) = stack.pop() {
            if depth >= MAX_BTREE_DEPTH || pgno == 0 {
                continue;
            }
            let page = self.read_page(pgno)?;
            let hdr_off = if pgno == 1 { 100 } else { 0 };
            match page[hdr_off] {
                0x0d => {
                    out.extend(self.read_leaf_page_rows(pgno, &schema)?);
                }
                0x05 => {
                    let children = parse_interior_children(&page, hdr_off);
                    for child in children.into_iter().rev() {
                        stack.push((child, depth + 1));
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }

    fn ensure_wal_file(&mut self, expected_ino: u64) -> Option<&mut File> {
        let needs_reopen = match &self.wal_file {
            Some((ino, _)) => expected_ino != 0 && *ino != expected_ino,
            None => true,
        };
        if needs_reopen {
            let f = File::open(&self.wal_path).ok()?;
            self.wal_file = Some((expected_ino, f));
        }
        self.wal_file.as_mut().map(|(_, f)| f)
    }

    /// Index existing committed WAL frames on startup WITHOUT decrypting historical 4 KiB pages;
    /// pages are decrypted lazily on demand via `read_page()` into the bounded 1 MiB page cache.
    fn catch_up_initial_wal(&mut self) -> Result<()> {
        let cur_wal = file_stamp(&self.wal_path);
        self.wal_stamp = cur_wal;
        let Some(ws) = cur_wal else {
            return Ok(());
        };
        if ws.size < WAL_HEADER_SIZE as u64 {
            return Ok(());
        }
        let mut hdr = [0u8; WAL_HEADER_SIZE];
        let Some(wf) = self.ensure_wal_file(ws.ino) else {
            return Ok(());
        };
        if wf.seek(SeekFrom::Start(0)).is_err() || wf.read_exact(&mut hdr).is_err() {
            return Ok(());
        }
        let magic = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
        let big_endian_cksum = match magic {
            0x377f_0682 => false,
            0x377f_0683 => true,
            _ => return Ok(()),
        };
        let hdr_cksum = wal_checksum(&hdr[..24], (0, 0), big_endian_cksum);
        let stored_hdr_cksum = (
            u32::from_be_bytes(hdr[24..28].try_into().unwrap()),
            u32::from_be_bytes(hdr[28..32].try_into().unwrap()),
        );
        if hdr_cksum != stored_hdr_cksum {
            self.wal_stamp = None;
            return Ok(());
        }
        let salt1: [u8; 4] = hdr[16..20].try_into().unwrap();
        let salt2: [u8; 4] = hdr[20..24].try_into().unwrap();
        let total_frames = ((ws.size as usize) - WAL_HEADER_SIZE) / WAL_FRAME_SIZE;

        let mut running_cksum = hdr_cksum;
        let mut committed_frame = 0usize;
        let mut committed_cksum = hdr_cksum;
        let mut pending: Vec<(u32, usize)> = Vec::new();
        let mut committed_index: HashMap<u32, usize> = HashMap::new();
        let mut frame_buf = vec![0u8; WAL_FRAME_SIZE];
        let mut buffered = BufReader::with_capacity(WAL_READ_BUF_BYTES, wf);

        for frame_idx in 0..total_frames {
            if buffered.read_exact(&mut frame_buf).is_err() {
                break;
            }
            if frame_buf[8..12] != salt1 || frame_buf[12..16] != salt2 {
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
                pending.push((pgno, frame_idx));
            }
            if commit_size > 0 {
                committed_frame = frame_idx + 1;
                committed_cksum = running_cksum;
                for (p, idx) in pending.drain(..) {
                    committed_index.insert(p, idx);
                }
            }
        }

        self.wal_salt = Some((salt1, salt2));
        self.wal_big_endian_cksum = big_endian_cksum;
        self.last_committed_frame = committed_frame;
        self.last_frame_cksum = committed_cksum;
        self.wal_frame_index = committed_index;
        Ok(())
    }

    fn reset_wal_cursor(&mut self) {
        self.wal_salt = None;
        self.last_committed_frame = 0;
        self.last_frame_cksum = (0, 0);
    }

    fn insert_page_cache(&mut self, pgno: u32, page: Arc<[u8; PAGE_SIZE]>) {
        self.page_cache_clock = self.page_cache_clock.wrapping_add(1);
        let tick = self.page_cache_clock;
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.page_cache.entry(pgno) {
            e.insert((tick, page));
            return;
        }
        if self.page_cache.len() >= PAGE_CACHE_CAPACITY {
            let evict = self
                .page_cache
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(&k, _)| k);
            if let Some(evict) = evict {
                self.page_cache.remove(&evict);
            }
        }
        self.page_cache.insert(pgno, (tick, page));
    }

    fn reload_schemas(&mut self) -> Result<()> {
        let master_schema = TableSchema {
            name: "sqlite_master".into(),
            rootpage: 1,
            columns: vec![
                "type".into(),
                "name".into(),
                "tbl_name".into(),
                "rootpage".into(),
                "sql".into(),
            ],
            rowid_alias_col: None,
        };
        let mut rows = Vec::new();
        let mut master_pages = BTreeSet::from([1u32]);
        let mut stack = vec![(1u32, 0usize)];
        while let Some((pgno, depth)) = stack.pop() {
            if depth >= MAX_BTREE_DEPTH || pgno == 0 {
                continue;
            }
            master_pages.insert(pgno);
            let page = self.read_page(pgno)?;
            let hdr_off = if pgno == 1 { 100 } else { 0 };
            match page[hdr_off] {
                0x0d => rows.extend(self.read_leaf_page_rows(pgno, &master_schema)?),
                0x05 => {
                    for child in parse_interior_children(&page, hdr_off).into_iter().rev() {
                        stack.push((child, depth + 1));
                    }
                }
                _ => {}
            }
        }

        let mut schemas = HashMap::new();
        for row in rows {
            if row.values.first().and_then(SqlValue::as_str) != Some("table") {
                continue;
            }
            let Some(name) = row.values.get(1).and_then(SqlValue::as_str) else {
                continue;
            };
            let Some(rootpage) = row.values.get(3).and_then(SqlValue::as_i64) else {
                continue;
            };
            if rootpage <= 0 {
                continue;
            }
            let sql = row.values.get(4).and_then(SqlValue::as_str).unwrap_or("");
            let (columns, rowid_alias_col) = parse_create_table_columns(sql);
            schemas.insert(
                name.to_string(),
                TableSchema {
                    name: name.to_string(),
                    rootpage: rootpage as u32,
                    columns,
                    rowid_alias_col,
                },
            );
        }
        self.schemas = schemas;
        self.master_pages = master_pages;
        Ok(())
    }

    /// Map every interior & leaf page of tracked tables (e.g. `Msg_`, `VoiceInfo`, `Name2Id`,
    /// `*_hardlink_info_*`) to its interned table ID by traversing ONLY interior pages (`0x05`).
    fn rebuild_tracked_page_map(&mut self) -> Result<()> {
        self.page_to_table.clear();
        self.table_names.clear();
        self.table_ids.clear();
        let Some(prefixes) = self.tracked_prefixes.as_ref() else {
            return Ok(());
        };
        let tracked: Vec<(String, u32)> = self
            .schemas
            .values()
            .filter(|s| {
                prefixes.is_empty()
                    || prefixes
                        .iter()
                        .any(|p| s.name.starts_with(p) || s.name.eq_ignore_ascii_case(p))
            })
            .map(|s| (s.name.clone(), s.rootpage))
            .collect();

        for (name, root) in tracked {
            let table_id = self.intern_table(&name);
            self.page_to_table.insert(root, table_id);
            let mut stack = vec![(root, 0usize)];
            while let Some((pgno, depth)) = stack.pop() {
                if depth >= MAX_BTREE_DEPTH || pgno == 0 {
                    continue;
                }
                let Ok(page) = self.read_page(pgno) else {
                    continue;
                };
                let hdr_off = if pgno == 1 { 100 } else { 0 };
                if page[hdr_off] == 0x05 {
                    let children = parse_interior_children(&page, hdr_off);
                    // In SQLite B-trees all leaves lie at the exact same depth: probing ONLY the
                    // first child tells us whether this entire level holds interior pages (0x05)
                    // or leaf pages (0x0d), avoiding reading leaf pages on startup.
                    let children_are_interior = children
                        .first()
                        .and_then(|&first| {
                            self.read_page(first).ok().map(|cp| {
                                let ch_off = if first == 1 { 100 } else { 0 };
                                cp[ch_off] == 0x05
                            })
                        })
                        .unwrap_or(false);
                    for child in children {
                        self.page_to_table.insert(child, table_id);
                        if children_are_interior {
                            stack.push((child, depth + 1));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn decode_leaf_cell(
        &mut self,
        page: &[u8; PAGE_SIZE],
        cell_off: usize,
        rowid_alias_col: Option<usize>,
    ) -> Result<TableRow> {
        let mut pos = cell_off;
        let (payload_len_u64, n1) = read_varint(&page[pos..self.usable_size])?;
        pos += n1;
        let (rowid_u64, n2) = read_varint(&page[pos..self.usable_size])?;
        pos += n2;
        let payload_len = payload_len_u64 as usize;
        let rowid = rowid_u64 as i64;

        let u = self.usable_size;
        let x = u - 35;
        let m = ((u - 12) * 32 / 255) - 23;
        let local_len = if payload_len <= x {
            payload_len
        } else {
            let k = m + ((payload_len - m) % (u - 4));
            if k <= x {
                k
            } else {
                m
            }
        };

        ensure!(
            pos + local_len <= self.usable_size,
            "leaf cell local payload out of bounds"
        );

        let payload_owned;
        let payload: &[u8] = if local_len == payload_len {
            &page[pos..pos + local_len]
        } else {
            ensure!(
                pos + local_len + 4 <= self.usable_size,
                "leaf cell overflow pointer out of bounds"
            );
            let mut buf = Vec::with_capacity(payload_len);
            buf.extend_from_slice(&page[pos..pos + local_len]);
            let mut next_pgno = u32::from_be_bytes(
                page[pos + local_len..pos + local_len + 4]
                    .try_into()
                    .unwrap(),
            );
            let chunk_cap = u - 4;
            let mut hops = 0usize;
            while buf.len() < payload_len && next_pgno != 0 {
                hops += 1;
                ensure!(
                    hops <= MAX_OVERFLOW_HOPS,
                    "overflow chain exceeded hop limit"
                );
                let ov_page = self.read_page(next_pgno)?;
                next_pgno = u32::from_be_bytes(ov_page[0..4].try_into().unwrap());
                let take = (payload_len - buf.len()).min(chunk_cap);
                buf.extend_from_slice(&ov_page[4..4 + take]);
            }
            ensure!(
                buf.len() == payload_len,
                "truncated overflow payload ({} < {})",
                buf.len(),
                payload_len
            );
            payload_owned = buf;
            &payload_owned
        };

        let mut values = decode_record(payload)?;
        if let Some(alias_idx) = rowid_alias_col {
            if matches!(values.get(alias_idx), Some(SqlValue::Null)) {
                values[alias_idx] = SqlValue::Int(rowid);
            }
        }
        Ok(TableRow { rowid, values })
    }
}

fn decrypt_with_crypto(
    crypto: DbCrypto,
    page_num_0: u32,
    raw: &[u8; PAGE_SIZE],
) -> Result<[u8; PAGE_SIZE]> {
    match crypto {
        DbCrypto::Plaintext => Ok(*raw),
        DbCrypto::SqlCipher4 { enc_key, mac_key } => {
            decrypt_page(&enc_key, &mac_key, page_num_0, raw)
        }
    }
}

fn parse_interior_children(page: &[u8; PAGE_SIZE], hdr_off: usize) -> Vec<u32> {
    if page[hdr_off] != 0x05 {
        return Vec::new();
    }
    let cell_count = u16::from_be_bytes([page[hdr_off + 3], page[hdr_off + 4]]) as usize;
    let right_most = u32::from_be_bytes(page[hdr_off + 8..hdr_off + 12].try_into().unwrap());
    let ptr_base = hdr_off + 12;
    let mut children = Vec::with_capacity(cell_count + 1);
    for i in 0..cell_count {
        let p_off = ptr_base + i * 2;
        if p_off + 2 > PAGE_SIZE {
            break;
        }
        let cell_off = u16::from_be_bytes([page[p_off], page[p_off + 1]]) as usize;
        if cell_off + 4 <= PAGE_SIZE {
            let left_child = u32::from_be_bytes(page[cell_off..cell_off + 4].try_into().unwrap());
            if left_child > 0 {
                children.push(left_child);
            }
        }
    }
    if right_most > 0 {
        children.push(right_most);
    }
    children
}

fn parse_interior_entries(
    page: &[u8; PAGE_SIZE],
    hdr_off: usize,
    usable_size: usize,
) -> (Vec<(u32, i64)>, u32) {
    if page[hdr_off] != 0x05 {
        return (Vec::new(), 0);
    }
    let cell_count = u16::from_be_bytes([page[hdr_off + 3], page[hdr_off + 4]]) as usize;
    let right_most = u32::from_be_bytes(page[hdr_off + 8..hdr_off + 12].try_into().unwrap());
    let ptr_base = hdr_off + 12;
    let mut entries = Vec::with_capacity(cell_count);
    for i in 0..cell_count {
        let p_off = ptr_base + i * 2;
        if p_off + 2 > usable_size {
            break;
        }
        let cell_off = u16::from_be_bytes([page[p_off], page[p_off + 1]]) as usize;
        if cell_off + 4 >= usable_size {
            continue;
        }
        let left_child = u32::from_be_bytes(page[cell_off..cell_off + 4].try_into().unwrap());
        if let Ok((key_u64, _)) = read_varint(&page[cell_off + 4..usable_size]) {
            entries.push((left_child, key_u64 as i64));
        }
    }
    (entries, right_most)
}

fn read_varint(buf: &[u8]) -> Result<(u64, usize)> {
    let mut val = 0u64;
    for (i, &b) in buf.iter().take(9).enumerate() {
        if i == 8 {
            val = (val << 8) | (b as u64);
            return Ok((val, 9));
        }
        val = (val << 7) | ((b & 0x7f) as u64);
        if (b & 0x80) == 0 {
            return Ok((val, i + 1));
        }
    }
    bail!("truncated SQLite varint");
}

fn decode_record(payload: &[u8]) -> Result<Vec<SqlValue>> {
    let (hdr_len_u64, mut hdr_pos) = read_varint(payload)?;
    let hdr_len = hdr_len_u64 as usize;
    ensure!(
        hdr_len <= payload.len() && hdr_pos <= hdr_len,
        "invalid SQLite record header length"
    );

    let mut serial_types = Vec::new();
    while hdr_pos < hdr_len {
        let (st, n) = read_varint(&payload[hdr_pos..hdr_len])?;
        hdr_pos += n;
        serial_types.push(st);
    }

    let mut data_pos = hdr_len;
    let mut values = Vec::with_capacity(serial_types.len());
    for st in serial_types {
        let val = match st {
            0 => SqlValue::Null,
            1 => {
                ensure!(data_pos < payload.len(), "truncated i8");
                let v = payload[data_pos] as i8 as i64;
                data_pos += 1;
                SqlValue::Int(v)
            }
            2 => {
                ensure!(data_pos + 2 <= payload.len(), "truncated i16");
                let v =
                    i16::from_be_bytes(payload[data_pos..data_pos + 2].try_into().unwrap()) as i64;
                data_pos += 2;
                SqlValue::Int(v)
            }
            3 => {
                ensure!(data_pos + 3 <= payload.len(), "truncated i24");
                let b = &payload[data_pos..data_pos + 3];
                let sign = if b[0] & 0x80 != 0 { 0xffu8 } else { 0x00u8 };
                let v = i32::from_be_bytes([sign, b[0], b[1], b[2]]) as i64;
                data_pos += 3;
                SqlValue::Int(v)
            }
            4 => {
                ensure!(data_pos + 4 <= payload.len(), "truncated i32");
                let v =
                    i32::from_be_bytes(payload[data_pos..data_pos + 4].try_into().unwrap()) as i64;
                data_pos += 4;
                SqlValue::Int(v)
            }
            5 => {
                ensure!(data_pos + 6 <= payload.len(), "truncated i48");
                let b = &payload[data_pos..data_pos + 6];
                let sign = if b[0] & 0x80 != 0 { 0xffu8 } else { 0x00u8 };
                let v = i64::from_be_bytes([sign, sign, b[0], b[1], b[2], b[3], b[4], b[5]]);
                data_pos += 6;
                SqlValue::Int(v)
            }
            6 => {
                ensure!(data_pos + 8 <= payload.len(), "truncated i64");
                let v = i64::from_be_bytes(payload[data_pos..data_pos + 8].try_into().unwrap());
                data_pos += 8;
                SqlValue::Int(v)
            }
            7 => {
                ensure!(data_pos + 8 <= payload.len(), "truncated f64");
                let v = f64::from_be_bytes(payload[data_pos..data_pos + 8].try_into().unwrap());
                data_pos += 8;
                SqlValue::Float(v)
            }
            8 => SqlValue::Int(0),
            9 => SqlValue::Int(1),
            10 | 11 => SqlValue::Null,
            n if n >= 12 && n % 2 == 0 => {
                let len = ((n - 12) / 2) as usize;
                ensure!(data_pos + len <= payload.len(), "truncated blob");
                let v = payload[data_pos..data_pos + len].to_vec();
                data_pos += len;
                SqlValue::Blob(v)
            }
            n => {
                let len = ((n - 13) / 2) as usize;
                ensure!(data_pos + len <= payload.len(), "truncated text");
                let s = String::from_utf8_lossy(&payload[data_pos..data_pos + len]).into_owned();
                data_pos += len;
                SqlValue::Text(s)
            }
        };
        values.push(val);
    }
    Ok(values)
}

/// SQLite WAL cumulative checksum over 8-byte aligned slices.
pub(crate) fn wal_checksum(data: &[u8], init: (u32, u32), big_endian: bool) -> (u32, u32) {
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

/// Parse column names (in declaration order) and optional `INTEGER PRIMARY KEY` rowid-alias column
/// index from a SQLite `CREATE TABLE` statement stored in `sqlite_master.sql`.
fn parse_create_table_columns(sql: &str) -> (Vec<String>, Option<usize>) {
    let Some(open) = sql.find('(') else {
        return (Vec::new(), None);
    };
    let Some(close) = sql.rfind(')') else {
        return (Vec::new(), None);
    };
    if close <= open {
        return (Vec::new(), None);
    }
    let body = &sql[open + 1..close];
    let mut defs = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for ch in body.chars() {
        match quote {
            Some(q) => {
                cur.push(ch);
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '\'' | '"' | '`' => {
                    quote = Some(ch);
                    cur.push(ch);
                }
                '(' => {
                    depth += 1;
                    cur.push(ch);
                }
                ')' => {
                    depth -= 1;
                    cur.push(ch);
                }
                ',' if depth == 0 => {
                    defs.push(std::mem::take(&mut cur));
                }
                _ => cur.push(ch),
            },
        }
    }
    if !cur.trim().is_empty() {
        defs.push(cur);
    }

    let mut cols = Vec::new();
    let mut rowid_alias = None;
    for def in defs {
        let trimmed = def.trim();
        if trimmed.is_empty() {
            continue;
        }
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("PRIMARY KEY")
            || upper.starts_with("UNIQUE")
            || upper.starts_with("CHECK")
            || upper.starts_with("FOREIGN KEY")
            || upper.starts_with("CONSTRAINT")
        {
            continue;
        }
        let (col_name, rest) = split_first_ident(trimmed);
        if col_name.is_empty() {
            continue;
        }
        let idx = cols.len();
        cols.push(col_name);
        let rest_tokens: Vec<&str> = rest.split_whitespace().collect();
        if rest_tokens.len() >= 3
            && rest_tokens[0].eq_ignore_ascii_case("INTEGER")
            && rest_tokens
                .windows(2)
                .any(|w| w[0].eq_ignore_ascii_case("PRIMARY") && w[1].eq_ignore_ascii_case("KEY"))
        {
            rowid_alias = Some(idx);
        }
    }
    (cols, rowid_alias)
}

fn split_first_ident(s: &str) -> (String, &str) {
    let s = s.trim_start();
    if let Some(first) = s.chars().next() {
        let close = match first {
            '"' => Some('"'),
            '`' => Some('`'),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(end_ch) = close {
            if let Some(pos) = s[1..].find(end_ch) {
                let ident = s[1..1 + pos].to_string();
                return (ident, &s[2 + pos..]);
            }
        }
    }
    let end = s
        .find(|c: char| c.is_whitespace() || c == '(' || c == ',')
        .unwrap_or(s.len());
    (s[..end].to_string(), &s[end..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wechat::crypto::{create_reserved_sqlite_db, encrypt_page};
    use rusqlite::Connection;

    #[test]
    fn tails_plaintext_sqlite_wal_commits_in_order_including_overflow_and_recall() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("message_0.db");
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_alice', 1);
             CREATE TABLE Msg_abc(
               local_id INTEGER PRIMARY KEY,
               sort_seq INTEGER,
               server_id INTEGER,
               local_type INTEGER,
               create_time INTEGER,
               message_content TEXT,
               real_sender_id INTEGER
             );
             INSERT INTO Msg_abc VALUES (1, 10, 1001, 1, 1700000001, 'initial row', 1);",
        )?;

        let mut cache = DerivedKeyCache::default();
        let mut reader =
            WalDbReader::open(&db_path, &[0u8; 32], &mut cache, Some(&["Msg_", "Name2Id"]))?;
        let init_rows = reader.read_rightmost_leaf_rows("Msg_abc")?;
        assert_eq!(init_rows.len(), 1);
        assert_eq!(init_rows[0].rowid, 1);
        assert_eq!(init_rows[0].values[0], SqlValue::Int(1));
        assert_eq!(
            init_rows[0].values[5],
            SqlValue::Text("initial row".to_string())
        );

        // Commit 1: insert a large (> 6 KB overflow) text message.
        let long_msg = "秘密文本-".repeat(1200);
        conn.execute(
            "INSERT INTO Msg_abc VALUES (2, 20, 1002, 1, 1700000002, ?1, 1)",
            [&long_msg],
        )?;
        // Commit 2 (before our next poll!): in-place recall overwrite of row 2!
        conn.execute(
            "UPDATE Msg_abc SET local_type = 10002, message_content = '<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>1002</newmsgid></revokemsg></sysmsg>' WHERE local_id = 2",
            [],
        )?;

        let commits = reader.poll_commits()?;
        assert_eq!(
            commits.len(),
            2,
            "must observe commit 1 (insert) and commit 2 (in-place recall) separately"
        );

        let schema = reader.schema("Msg_abc").unwrap().clone();
        // Inspect Commit 1 -> original long overflow text is captured intact!
        reader.apply_commit(&commits[0])?;
        let mut saw_original = false;
        for &pgno in &commits[0].changed_pages {
            if reader.table_for_page(pgno) == Some("Msg_abc") {
                for r in reader.read_leaf_page_rows(pgno, &schema)? {
                    if r.rowid == 2 {
                        assert_eq!(r.values[3], SqlValue::Int(1));
                        assert_eq!(r.values[5], SqlValue::Text(long_msg.clone()));
                        saw_original = true;
                    }
                }
            }
        }
        assert!(
            saw_original,
            "must capture pre-recall overflow message from commit 1"
        );

        // Inspect Commit 2 -> recall overwrite is observed second!
        reader.apply_commit(&commits[1])?;
        let mut saw_recall = false;
        for &pgno in &commits[1].changed_pages {
            if reader.table_for_page(pgno) == Some("Msg_abc") {
                for r in reader.read_leaf_page_rows(pgno, &schema)? {
                    if r.rowid == 2 {
                        assert_eq!(r.values[3], SqlValue::Int(10002));
                        saw_recall = true;
                    }
                }
            }
        }
        assert!(saw_recall, "must observe in-place recall in commit 2");
        Ok(())
    }

    #[test]
    fn tails_sqlcipher4_encrypted_db_and_wal_in_memory() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let plain_base = tmp.path().join("plain_base.db");
        {
            let c = create_reserved_sqlite_db(&plain_base)?;
            c.execute_batch(
                "CREATE TABLE Msg_enc(
                   local_id INTEGER PRIMARY KEY,
                   sort_seq INTEGER,
                   server_id INTEGER,
                   local_type INTEGER,
                   create_time INTEGER,
                   message_content TEXT
                 );
                 INSERT INTO Msg_enc VALUES (1, 10, 501, 1, 1700000010, 'hello encrypted base');",
            )?;
        }
        let plain_after = tmp.path().join("plain_after.db");
        std::fs::copy(&plain_base, &plain_after)?;
        {
            let c = Connection::open(&plain_after)?;
            c.execute(
                "INSERT INTO Msg_enc VALUES (2, 20, 502, 1, 1700000020, 'realtime wal msg')",
                [],
            )?;
        }

        let raw_key = [0x33u8; 32];
        let salt = [0x77u8; 16];
        let iv = [0x55u8; 16];
        let mut cache = DerivedKeyCache::default();
        let (enc_key, mac_key) = cache.get_or_derive(&raw_key, &salt);

        let base_bytes = std::fs::read(&plain_base)?;
        let after_bytes = std::fs::read(&plain_after)?;
        let enc_db_path = tmp.path().join("enc.db");
        let mut enc_out = Vec::with_capacity(base_bytes.len());
        for (pno, page) in base_bytes.as_chunks::<PAGE_SIZE>().0.iter().enumerate() {
            enc_out.extend_from_slice(&encrypt_page(
                &enc_key, &mac_key, &salt, &iv, pno as u32, page,
            )?);
        }
        std::fs::write(&enc_db_path, &enc_out)?;

        // Open encrypted DB directly in memory (zero temp files).
        let mut reader = WalDbReader::open(&enc_db_path, &raw_key, &mut cache, Some(&["Msg_"]))?;
        let base_rows = reader.read_rightmost_leaf_rows("Msg_enc")?;
        assert_eq!(base_rows.len(), 1);
        assert_eq!(
            base_rows[0].values[5],
            SqlValue::Text("hello encrypted base".into())
        );

        // Now synthesize an encrypted WAL commit with valid cumulative SQLite WAL checksums.
        let mut wal = vec![0u8; WAL_HEADER_SIZE];
        wal[0..4].copy_from_slice(&0x377f_0682u32.to_be_bytes());
        wal[8..12].copy_from_slice(&(PAGE_SIZE as u32).to_be_bytes());
        wal[16..20].copy_from_slice(&[1, 2, 3, 4]);
        wal[20..24].copy_from_slice(&[5, 6, 7, 8]);
        let (h0, h1) = wal_checksum(&wal[..24], (0, 0), false);
        wal[24..28].copy_from_slice(&h0.to_be_bytes());
        wal[28..32].copy_from_slice(&h1.to_be_bytes());

        let changed: Vec<(usize, &[u8; PAGE_SIZE])> = after_bytes
            .as_chunks::<PAGE_SIZE>()
            .0
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                let start = i * PAGE_SIZE;
                start + PAGE_SIZE > base_bytes.len() || &base_bytes[start..start + PAGE_SIZE] != *p
            })
            .collect();
        let total_pages = (after_bytes.len() / PAGE_SIZE) as u32;
        let mut running = (h0, h1);
        for (idx, (pno, plain_page)) in changed.iter().enumerate() {
            let enc_page = encrypt_page(&enc_key, &mac_key, &salt, &iv, *pno as u32, plain_page)?;
            let mut fh = [0u8; WAL_FRAME_HEADER_SIZE];
            fh[0..4].copy_from_slice(&((*pno as u32) + 1).to_be_bytes());
            let commit_sz = if idx + 1 == changed.len() {
                total_pages
            } else {
                0
            };
            fh[4..8].copy_from_slice(&commit_sz.to_be_bytes());
            fh[8..12].copy_from_slice(&[1, 2, 3, 4]);
            fh[12..16].copy_from_slice(&[5, 6, 7, 8]);
            running = wal_checksum(&fh[0..8], running, false);
            running = wal_checksum(&enc_page, running, false);
            fh[16..20].copy_from_slice(&running.0.to_be_bytes());
            fh[20..24].copy_from_slice(&running.1.to_be_bytes());
            wal.extend_from_slice(&fh);
            wal.extend_from_slice(&enc_page);
        }
        std::fs::write(format!("{}-wal", enc_db_path.display()), &wal)?;

        let commits = reader.poll_commits()?;
        assert_eq!(commits.len(), 1);
        reader.apply_commit(&commits[0])?;
        let rows = reader.read_rightmost_leaf_rows("Msg_enc")?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].rowid, 2);
        assert_eq!(rows[1].values[5], SqlValue::Text("realtime wal msg".into()));
        Ok(())
    }

    #[test]
    fn handles_btree_page_splits_and_wal_checkpoint_truncate() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("split_ckpt.db");
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE Msg_split(
               local_id INTEGER PRIMARY KEY,
               sort_seq INTEGER,
               server_id INTEGER,
               local_type INTEGER,
               create_time INTEGER,
               message_content TEXT
             );
             INSERT INTO Msg_split VALUES (1, 1, 101, 1, 1700000001, 'seed');",
        )?;

        let mut cache = DerivedKeyCache::default();
        let mut reader = WalDbReader::open(&db_path, &[0u8; 32], &mut cache, Some(&["Msg_"]))?;

        // Force multiple leaf splits inside a single transaction.
        let tx = conn.unchecked_transaction()?;
        for i in 2..=120i64 {
            let body = format!("msg-{i}-{}", "x".repeat(180));
            tx.execute(
                "INSERT INTO Msg_split VALUES (?1, ?1, ?2, 1, 1700000002, ?3)",
                rusqlite::params![i, 100 + i, body],
            )?;
        }
        tx.commit()?;

        let commits = reader.poll_commits()?;
        assert_eq!(commits.len(), 1);
        reader.apply_commit(&commits[0])?;
        let schema = reader.schema("Msg_split").unwrap().clone();
        let mut seen_ids = BTreeSet::new();
        for &pgno in &commits[0].changed_pages {
            if reader.table_for_page(pgno) == Some("Msg_split") {
                for r in reader.read_leaf_page_rows(pgno, &schema)? {
                    seen_ids.insert(r.rowid);
                }
            }
        }
        assert!(seen_ids.contains(&120), "must track newly split leaf pages");
        assert!(seen_ids.len() >= 119);

        // Now insert row 121, checkpoint+truncate WAL, then insert row 122 into the fresh WAL.
        conn.execute(
            "INSERT INTO Msg_split VALUES (121, 121, 221, 1, 1700000003, 'pre-checkpoint')",
            [],
        )?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        conn.execute(
            "INSERT INTO Msg_split VALUES (122, 122, 222, 1, 1700000004, 'post-checkpoint')",
            [],
        )?;

        let ckpt_commits = reader.poll_commits()?;
        assert!(!ckpt_commits.is_empty());
        assert!(ckpt_commits[0].checkpoint_reset);
        for c in &ckpt_commits {
            reader.apply_commit(c)?;
        }
        let tail = reader.read_rightmost_leaf_rows("Msg_split")?;
        let tail_ids: Vec<i64> = tail.iter().map(|r| r.rowid).collect();
        assert!(tail_ids.contains(&121));
        assert!(tail_ids.contains(&122));
        Ok(())
    }

    #[test]
    fn tracks_new_table_created_on_non_page1_multipage_sqlite_master() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("multipage_master.db");
        let conn = rusqlite::Connection::open(&db_path)?;
        conn.execute_batch("PRAGMA page_size = 4096; PRAGMA journal_mode = WAL;")?;

        // Create 60 Msg_* tables with realistic column lists so sqlite_master spans multiple pages
        // (Page 1 becomes an interior 0x05 page with separate leaf pages).
        for i in 0..60 {
            conn.execute_batch(&format!(
                "CREATE TABLE Msg_{i:032x} (
                    local_id INTEGER PRIMARY KEY,
                    server_id INTEGER,
                    local_type INTEGER,
                    sort_seq INTEGER,
                    real_sender_id INTEGER,
                    create_time INTEGER,
                    status INTEGER,
                    upload_status INTEGER,
                    download_status INTEGER,
                    server_seq INTEGER,
                    origin_source INTEGER,
                    source TEXT,
                    message_content BLOB,
                    compress_content BLOB,
                    packed_info_data BLOB,
                    WCDB_CT_message_content INTEGER,
                    WCDB_CT_source INTEGER
                );"
            ))?;
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;

        let mut cache = DerivedKeyCache::default();
        let mut reader = WalDbReader::open(&db_path, &[0u8; 32], &mut cache, Some(&["Msg_"]))?;
        assert!(
            reader.master_pages.len() > 1,
            "expected multi-page sqlite_master, got {} page(s)",
            reader.master_pages.len()
        );

        // Now create a brand-new Msg_* table AND insert a message in WAL without touching Page 1.
        let new_tbl = "Msg_ffffffffffffffffffffffffffffffff";
        conn.execute_batch(&format!(
            "CREATE TABLE {new_tbl} (
                local_id INTEGER PRIMARY KEY,
                sort_seq INTEGER,
                server_id INTEGER,
                local_type INTEGER,
                create_time INTEGER,
                message_content TEXT
            );
            INSERT INTO {new_tbl} VALUES (1, 100, 99999, 1, 1700000123, 'brand new room msg');"
        ))?;

        let commits = reader.poll_commits()?;
        assert!(!commits.is_empty());
        for c in &commits {
            reader.apply_commit(c)?;
        }
        assert!(
            reader.schema(new_tbl).is_some(),
            "WalDbReader must detect newly created table on multi-page sqlite_master"
        );
        let rows = reader.read_rightmost_leaf_rows(new_tbl)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].rowid, 1);
        Ok(())
    }
}
