//! Read-only physical pages for the realtime collector. Polling owns changed page bytes so
//! SQLite can rewrite or truncate the WAL without replacing an already captured commit's pages.

use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Instant, UNIX_EPOCH},
};

use anyhow::{ensure, Context, Result};
use wx_sqlcipher_vfs::{
    scan_committed_wal, wal_page_offset, WalCursor, SQLITE_HEADER, WAL_HEADER_SIZE,
};

use crate::wechat::crypto::{decrypt_page, DerivedKeyCache, PAGE_SIZE, SALT_SIZE};

const PAGE_CACHE_CAPACITY: usize = 256;
const IDLE_REUSE_PEEK_MS: u128 = 30_000;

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

/// Physical page view of a single SQLCipher 4.x or plaintext database and its WAL.
pub(super) struct WalPages {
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
    /// File identity and cursor captured together at the last successful poll.
    wal_cursor: (u64, WalCursor),
    /// Compact index of latest committed WAL frames (`1-based pgno -> 0-based frame_idx`).
    /// Keeps memory tiny (8B/page) instead of caching every 4 KiB WAL page in RAM.
    wal_frame_index: HashMap<u32, usize>,
    /// Unified bounded LRU cache for decrypted pages (covering both WAL & base `.db`, <= 1 MiB).
    page_cache: HashMap<u32, (u64, Arc<[u8; PAGE_SIZE]>)>,
    page_cache_clock: u64,
}

impl WalPages {
    pub(super) fn open(
        db_path: PathBuf,
        raw_key: &[u8; 32],
        key_cache: &mut DerivedKeyCache,
    ) -> Result<Self> {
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
            wal_cursor: (0, WalCursor::default()),
            wal_frame_index: HashMap::new(),
            page_cache: HashMap::new(),
            page_cache_clock: 0,
        };
        reader.insert_page_cache(1, Arc::new(plain0));
        // Index existing WAL frames without decrypting historical pages (lazy on-demand decrypt).
        reader.catch_up_initial_wal()?;
        // If page 1 has a committed WAL frame, drop the base page 1 from cache so WAL wins.
        if reader.wal_frame_index.contains_key(&1) {
            reader.page_cache.remove(&1);
        }
        Ok(reader)
    }

    pub(super) fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub(super) fn usable_size(&self) -> usize {
        self.usable_size
    }

    pub(super) fn apply_commit(&mut self, commit: &WalCommit) {
        if commit.checkpoint_reset {
            self.wal_frame_index.clear();
            self.page_cache.clear();
            self.page_cache_clock = 0;
        }
        for (&pgno, (frame_idx, page)) in &commit.pages {
            self.wal_frame_index.insert(pgno, *frame_idx);
            self.insert_page_cache(pgno, Arc::clone(page));
        }
    }

    /// Re-read the WAL generation and base pages cleanly on the next poll.
    pub(super) fn reset_poll(&mut self) {
        self.db_stamp = None;
        self.wal_stamp = None;
        self.wal_file = None;
        self.page_cache.clear();
        self.page_cache_clock = 0;
        self.wal_cursor.1.reset();
    }

    /// Check `-wal` (and `.db` checkpoint) for newly committed transactions since the last poll.
    /// Returns commits in exact transaction order WITHOUT mutating `wal_frame_index` yet — call
    /// `apply_commit(&commit)` in order so each transaction can be inspected before the next
    /// commit overwrites the same page.
    pub(super) fn poll_commits(&mut self) -> Result<Vec<WalCommit>> {
        let cur_db = file_stamp(&self.db_path);
        let cur_wal = file_stamp(&self.wal_path);
        // Recheck the WAL periodically even with unchanged metadata: SQLite can reuse a
        // same-size WAL within one filesystem timestamp tick after a RESTART checkpoint.
        if cur_wal == self.wal_stamp
            && cur_db == self.db_stamp
            && self.last_idle_peek.elapsed().as_millis() < IDLE_REUSE_PEEK_MS
        {
            return Ok(Vec::new());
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

        let mut commits = Vec::new();
        let reset = if let Some(ws) = cur_wal {
            // Stage cursor and page payloads together, so a failed poll cannot skip commits.
            let (ino, previous) = self.wal_cursor;
            let had_generation = previous.has_generation();
            let replaced = ino != ws.ino && had_generation;
            let mut cursor = if replaced {
                WalCursor::default()
            } else {
                previous
            };
            let crypto = self.crypto;
            let Some(wal) = self.ensure_wal_file(ws.ino) else {
                self.wal_stamp = None;
                return Ok(Vec::new());
            };
            let poll = cursor.poll(
                wal,
                PAGE_SIZE,
                |pgno, raw| {
                    Ok(Arc::new(decrypt_with_crypto(
                        crypto,
                        pgno - 1,
                        raw.try_into()?,
                    )?))
                },
                |commit| {
                    let pages = std::mem::take(&mut commit.pages);
                    commits.push(WalCommit {
                        changed_pages: pages.keys().copied().collect(),
                        checkpoint_reset: false,
                        pages,
                    });
                },
            );
            if poll.as_ref().map_or(true, |result| result.retry) {
                self.wal_stamp = None;
            }
            let poll = poll?;
            if poll.retry && !cursor.has_generation() {
                return Ok(Vec::new());
            }
            self.wal_cursor = (ws.ino, cursor);
            poll.reset || replaced || (db_changed && !had_generation)
        } else {
            self.wal_file = None;
            self.wal_cursor.1.reset() || db_changed
        };

        if reset {
            if let Some(first) = commits.first_mut() {
                first.checkpoint_reset = true;
            } else {
                commits.push(WalCommit {
                    changed_pages: BTreeSet::new(),
                    checkpoint_reset: true,
                    pages: HashMap::new(),
                });
            }
        }
        Ok(commits)
    }

    /// Read a single 1-based page from the bounded cache, on-demand from the latest committed WAL
    /// frame, or on-demand from the kept-open base `.db` file.
    pub(super) fn read_page(&mut self, pgno: u32) -> Result<Arc<[u8; PAGE_SIZE]>> {
        ensure!(pgno >= 1, "SQLite page numbers are 1-based");
        if let Some((tick, p)) = self.page_cache.get_mut(&pgno) {
            self.page_cache_clock = self.page_cache_clock.wrapping_add(1);
            *tick = self.page_cache_clock;
            return Ok(Arc::clone(p));
        }

        let crypto = self.crypto;
        if let Some(&frame_idx) = self.wal_frame_index.get(&pgno) {
            let offset = wal_page_offset(frame_idx, PAGE_SIZE);
            let ino = self.wal_stamp.map(|s| s.ino).unwrap_or(0);
            let wal_res: Result<[u8; PAGE_SIZE]> = (|| {
                let wf = self.ensure_wal_file(ino).ok_or_else(|| {
                    anyhow::anyhow!(
                        "WAL file unavailable while reading committed page {pgno} (frame {frame_idx})"
                    )
                })?;
                let mut raw = [0u8; PAGE_SIZE];
                wf.seek(SeekFrom::Start(offset)).with_context(|| {
                    format!("failed to seek WAL frame {frame_idx} for page {pgno}")
                })?;
                wf.read_exact(&mut raw).with_context(|| {
                    format!("failed to read WAL frame {frame_idx} for page {pgno}")
                })?;
                decrypt_with_crypto(crypto, pgno - 1, &raw).with_context(|| {
                    format!("failed to decrypt WAL frame {frame_idx} for page {pgno}")
                })
            })();
            match wal_res {
                Ok(dec) => {
                    let plain = Arc::new(dec);
                    self.insert_page_cache(pgno, Arc::clone(&plain));
                    return Ok(plain);
                }
                Err(err) => {
                    // Never fall back silently to a stale base `.db` page when a committed WAL
                    // frame cannot be read/decrypted (e.g. concurrent checkpoint/truncation):
                    // invalidate stamps so the caller's retry poll observes the checkpoint cleanly.
                    self.wal_stamp = None;
                    self.db_stamp = None;
                    self.wal_file = None;
                    return Err(
                        err.context(format!("WAL read failed for {}", self.wal_path.display()))
                    );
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
        let Some(wf) = self.ensure_wal_file(ws.ino) else {
            return Ok(());
        };
        match scan_committed_wal(wf, PAGE_SIZE) {
            Ok(Some(idx)) => {
                self.wal_cursor = (ws.ino, idx.cursor);
                self.wal_frame_index = idx.page_frames;
            }
            Ok(None) => {}
            Err(_) => {
                self.wal_stamp = None;
            }
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn read_page_errors_instead_of_returning_stale_base_page_when_wal_truncated() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("stale_guard.db");
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE Msg_t (local_id INTEGER PRIMARY KEY, body TEXT);
             INSERT INTO Msg_t VALUES (1, 'base');
             PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO Msg_t VALUES (2, 'wal_only');",
        )?;

        let mut cache = DerivedKeyCache::default();
        let mut reader = WalPages::open(db_path.clone(), &[0u8; 32], &mut cache)?;
        let wal_pgno = reader
            .wal_frame_index
            .keys()
            .copied()
            .find(|&p| p != 1)
            .expect("expected non-header page in WAL");
        // Evict page from cache and truncate WAL underneath the reader to simulate concurrent checkpoint.
        reader.page_cache.remove(&wal_pgno);
        std::fs::write(&reader.wal_path, [])?;

        let err = reader.read_page(wal_pgno);
        assert!(
            err.is_err(),
            "read_page must error instead of silently returning stale base .db page"
        );
        assert!(
            reader.wal_stamp.is_none(),
            "failed WAL read must invalidate wal_stamp so next poll recovers cleanly"
        );
        Ok(())
    }
}
