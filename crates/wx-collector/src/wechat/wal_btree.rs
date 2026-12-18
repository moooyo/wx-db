//! In-memory SQLite table B-tree decoding and changed-page routing for realtime WAL capture.
//! Physical page reads and commit overlays are handled by `pages::WalPages`.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{bail, ensure, Result};

use crate::wechat::crypto::{DerivedKeyCache, PAGE_SIZE};

mod pages;

pub use pages::WalCommit;
use pages::WalPages;

const MAX_OVERFLOW_HOPS: usize = 4096;
const MAX_BTREE_DEPTH: usize = 32;
const INITIAL_OVERFLOW_BUF_CAP: usize = 64 * 1024;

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

/// Realtime table reader over commit-ordered database pages.
pub struct WalDbReader {
    pages: WalPages,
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
        let mut reader = Self {
            pages: WalPages::open(db_path.into(), raw_key, key_cache)?,
            schemas: HashMap::new(),
            master_pages: BTreeSet::from([1]),
            table_names: Vec::new(),
            table_ids: HashMap::new(),
            page_to_table: HashMap::new(),
            tracked_prefixes: tracked_prefixes
                .map(|ps| ps.iter().map(|s| (*s).to_string()).collect()),
        };
        reader.reload_schemas()?;
        reader.rebuild_tracked_page_map()?;
        Ok(reader)
    }

    pub fn db_path(&self) -> &Path {
        self.pages.db_path()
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

    /// Apply a commit, then update table ownership for changed schema or interior pages.
    pub fn apply_commit(&mut self, commit: &WalCommit) -> Result<()> {
        self.pages.apply_commit(commit);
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
                self.pages.reset_poll();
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
            let page = match self.read_page(pgno) {
                Ok(p) => p,
                Err(err) => {
                    self.pages.reset_poll();
                    return Err(err);
                }
            };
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
        Ok(())
    }

    /// Reset WAL cursor and page stamps so the next `poll_commits()` performs a clean recovery scan.
    pub fn reset_poll(&mut self) {
        self.pages.reset_poll();
    }

    /// Poll new commits without applying their overlays. Apply each returned commit in order.
    pub fn poll_commits(&mut self) -> Result<Vec<WalCommit>> {
        self.pages.poll_commits()
    }

    /// Read a 1-based page from the current commit view.
    pub fn read_page(&mut self, pgno: u32) -> Result<Arc<[u8; PAGE_SIZE]>> {
        self.pages.read_page(pgno)
    }

    /// Parse all rows stored on a single table B-tree leaf page (`0x0d`).
    /// Returns an empty vec if `pgno` is not a table leaf page (e.g. interior/index/overflow page).
    /// Propagates page-read / decrypt errors (including overflow pages) so callers never advance
    /// cursors past a torn page.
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
        let usable_size = self.pages.usable_size();
        let mut rows = Vec::with_capacity(cell_count);
        for i in 0..cell_count {
            let p_off = ptr_base + i * 2;
            if p_off + 2 > usable_size {
                break;
            }
            let cell_off = u16::from_be_bytes([page[p_off], page[p_off + 1]]) as usize;
            if cell_off >= usable_size {
                continue;
            }
            match decode_leaf_cell(
                &page,
                cell_off,
                usable_size,
                schema.rowid_alias_col,
                |pgno| self.pages.read_page(pgno),
            ) {
                Ok(row) => rows.push(row),
                Err(CellDecodeError::PageRead(err)) => return Err(err),
                Err(CellDecodeError::Malformed) => {}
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
                        parse_interior_entries(&page, hdr_off, self.pages.usable_size());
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
                let page = self.read_page(pgno)?;
                let hdr_off = if pgno == 1 { 100 } else { 0 };
                if page[hdr_off] == 0x05 {
                    let children = parse_interior_children(&page, hdr_off);
                    // In SQLite B-trees all leaves lie at the exact same depth: probing ONLY the
                    // first child tells us whether this entire level holds interior pages (0x05)
                    // or leaf pages (0x0d), avoiding reading leaf pages on startup.
                    let children_are_interior = if let Some(&first) = children.first() {
                        let cp = self.read_page(first)?;
                        let ch_off = if first == 1 { 100 } else { 0 };
                        cp[ch_off] == 0x05
                    } else {
                        false
                    };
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
}

enum CellDecodeError {
    PageRead(anyhow::Error),
    Malformed,
}

fn decode_leaf_cell(
    page: &[u8; PAGE_SIZE],
    cell_off: usize,
    usable_size: usize,
    rowid_alias_col: Option<usize>,
    mut read_page: impl FnMut(u32) -> Result<Arc<[u8; PAGE_SIZE]>>,
) -> std::result::Result<TableRow, CellDecodeError> {
    let mut pos = cell_off;
    let (payload_len_u64, n1) =
        read_varint(&page[pos..usable_size]).map_err(|_| CellDecodeError::Malformed)?;
    pos += n1;
    let (rowid_u64, n2) =
        read_varint(&page[pos..usable_size]).map_err(|_| CellDecodeError::Malformed)?;
    pos += n2;
    let payload_len = usize::try_from(payload_len_u64).map_err(|_| CellDecodeError::Malformed)?;
    let rowid = rowid_u64 as i64;

    let x = usable_size - 35;
    let m = ((usable_size - 12) * 32 / 255) - 23;
    let local_len = if payload_len <= x {
        payload_len
    } else {
        let k = m + ((payload_len - m) % (usable_size - 4));
        if k <= x {
            k
        } else {
            m
        }
    };

    if pos + local_len > usable_size {
        return Err(CellDecodeError::Malformed);
    }

    let max_payload_len =
        local_len.saturating_add(MAX_OVERFLOW_HOPS.saturating_mul(usable_size.saturating_sub(4)));
    if payload_len > max_payload_len {
        return Err(CellDecodeError::Malformed);
    }

    let payload_owned;
    let payload: &[u8] = if local_len == payload_len {
        &page[pos..pos + local_len]
    } else {
        if pos + local_len + 4 > usable_size {
            return Err(CellDecodeError::Malformed);
        }
        let mut buf = Vec::with_capacity(payload_len.min(INITIAL_OVERFLOW_BUF_CAP));
        buf.extend_from_slice(&page[pos..pos + local_len]);
        let mut next_pgno = u32::from_be_bytes(
            page[pos + local_len..pos + local_len + 4]
                .try_into()
                .unwrap(),
        );
        let chunk_cap = usable_size - 4;
        let mut hops = 0usize;
        while buf.len() < payload_len && next_pgno != 0 {
            hops += 1;
            if hops > MAX_OVERFLOW_HOPS {
                return Err(CellDecodeError::Malformed);
            }
            let ov_page = read_page(next_pgno).map_err(CellDecodeError::PageRead)?;
            next_pgno = u32::from_be_bytes(ov_page[0..4].try_into().unwrap());
            let take = (payload_len - buf.len()).min(chunk_cap);
            buf.extend_from_slice(&ov_page[4..4 + take]);
        }
        if buf.len() != payload_len {
            return Err(CellDecodeError::Malformed);
        }
        payload_owned = buf;
        &payload_owned
    };

    let mut values = decode_record(payload).map_err(|_| CellDecodeError::Malformed)?;
    if let Some(alias_idx) = rowid_alias_col {
        if matches!(values.get(alias_idx), Some(SqlValue::Null)) {
            values[alias_idx] = SqlValue::Int(rowid);
        }
    }
    Ok(TableRow { rowid, values })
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
    use wx_sqlcipher_vfs::{wal_checksum, WAL_FRAME_HEADER_SIZE, WAL_HEADER_SIZE};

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
        // Captured commit pages must still yield the original after SQLite replaces the base
        // pages with the recalled version and truncates the WAL frames we read.
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let wal = db_path.with_extension("db-wal");
        assert_eq!(std::fs::metadata(wal)?.len(), 0);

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

    #[test]
    fn read_leaf_page_rows_propagates_overflow_page_read_error() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let plain_path = tmp.path().join("plain_ov.db");
        {
            let c = create_reserved_sqlite_db(&plain_path)?;
            let big = "Z".repeat(5_000);
            c.execute_batch(
                "CREATE TABLE Msg_ov(
                   local_id INTEGER PRIMARY KEY,
                   sort_seq INTEGER,
                   server_id INTEGER,
                   local_type INTEGER,
                   create_time INTEGER,
                   message_content TEXT
                 );
                 INSERT INTO Msg_ov VALUES (1, 1, 101, 1, 1700000001, 'small-1');",
            )?;
            c.execute(
                "INSERT INTO Msg_ov VALUES (2, 2, 102, 1, 1700000002, ?1)",
                rusqlite::params![big],
            )?;
            c.execute(
                "INSERT INTO Msg_ov VALUES (3, 3, 103, 1, 1700000003, 'small-3')",
                [],
            )?;
        }

        let raw_key = [0x44u8; 32];
        let salt = [0x88u8; 16];
        let iv = [0x66u8; 16];
        let mut cache = DerivedKeyCache::default();
        let (enc_key, mac_key) = cache.get_or_derive(&raw_key, &salt);

        let plain_bytes = std::fs::read(&plain_path)?;
        let enc_db_path = tmp.path().join("enc_ov.db");
        let mut enc_out = Vec::with_capacity(plain_bytes.len());
        for (pno, page) in plain_bytes.as_chunks::<PAGE_SIZE>().0.iter().enumerate() {
            enc_out.extend_from_slice(&encrypt_page(
                &enc_key, &mac_key, &salt, &iv, pno as u32, page,
            )?);
        }
        std::fs::write(&enc_db_path, &enc_out)?;

        let mut reader = WalDbReader::open(&enc_db_path, &raw_key, &mut cache, Some(&["Msg_"]))?;
        let schema = reader.schema("Msg_ov").unwrap().clone();
        let rootpage = schema.rootpage;
        let total_pages = plain_bytes.len() / PAGE_SIZE;
        assert!(total_pages > rootpage as usize, "expected overflow page");

        // Corrupt the encrypted overflow page (simulating a torn checkpoint page) while keeping
        // the leaf page itself valid so rows 1 and 3 still decode.
        let ov_pno_0based = total_pages - 1;
        let mut torn = enc_out.clone();
        torn[ov_pno_0based * PAGE_SIZE + 64] ^= 0xFF;
        std::fs::write(&enc_db_path, &torn)?;
        reader.reset_poll();

        let err = reader.read_leaf_page_rows(rootpage, &schema);
        assert!(
            err.is_err(),
            "read_leaf_page_rows must propagate overflow read_page errors instead of dropping row 2"
        );

        // Restore intact page and verify all 3 rows decode cleanly on retry.
        std::fs::write(&enc_db_path, &enc_out)?;
        reader.reset_poll();
        let rows = reader.read_leaf_page_rows(rootpage, &schema)?;
        let ids: Vec<i64> = rows.iter().map(|r| r.rowid).collect();
        assert_eq!(ids, vec![1, 2, 3]);
        Ok(())
    }

    #[test]
    fn decode_leaf_cell_rejects_oversized_payload_varint_without_oom() {
        let mut page = [0u8; PAGE_SIZE];
        // 9-byte SQLite varint encoding u64::MAX (0xFF x 9) followed by rowid = 1.
        let cell_off = 100usize;
        page[cell_off..cell_off + 9].fill(0xFF);
        page[cell_off + 9] = 0x01;

        let mut read_calls = 0usize;
        let res = decode_leaf_cell(&page, cell_off, PAGE_SIZE, None, |_| {
            read_calls += 1;
            bail!("unexpected overflow page read")
        });
        assert!(matches!(res, Err(CellDecodeError::Malformed)));
        assert_eq!(read_calls, 0);
    }
}
