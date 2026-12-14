//! Operator-owned drop directory: producers atomically publish each immutable *.jsonl file once.
//! No source is deleted or renamed. Replaying a file after restart is safe.
use crate::Archive;
use anyhow::{ensure, Result};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::BufReader,
    path::{Path, PathBuf},
};

pub struct Inbox {
    path: PathBuf,
    complete: BTreeSet<PathBuf>,
    rejected: BTreeSet<PathBuf>,
    cursor: Option<PathBuf>,
}
#[derive(Debug, Default, serde::Serialize)]
pub struct Scan {
    pub imported: usize,
    pub finished: usize,
    pub rejected: usize,
}
impl Inbox {
    pub fn open(path: &Path, archive: &Archive) -> Result<Self> {
        ensure!(
            path.is_dir() && !path.is_symlink(),
            "expected a local input directory"
        );
        let path = path.canonicalize()?;
        let archive = archive.root.canonicalize()?;
        ensure!(
            !path.starts_with(&archive) && !archive.starts_with(&path),
            "inbox must be outside the archive"
        );
        Ok(Self {
            path,
            complete: BTreeSet::new(),
            rejected: BTreeSet::new(),
            cursor: None,
        })
    }
    pub fn scan(&mut self, archive: &mut Archive) -> Result<Scan> {
        self.scan_batches(|batch| Ok(archive.append(&batch)?.inserted))
    }

    pub fn scan_batches(
        &mut self,
        mut apply: impl FnMut(Vec<Vec<u8>>) -> Result<usize>,
    ) -> Result<Scan> {
        ensure!(!self.path.is_symlink(), "unexpected inbox link");
        // This is a bounded drop surface, not an ever-growing durable queue.
        // Rotating all attempts (including failures) avoids head-of-line blocking.
        let mut files = BTreeSet::new();
        for (index, entry) in fs::read_dir(&self.path)?.enumerate() {
            ensure!(index < 4096, "inbox exceeds 4096 directory entries");
            let e = entry?;
            let p = e.path();
            if e.file_type()?.is_file() && p.extension().is_some_and(|x| x == "jsonl") {
                files.insert(p);
            }
        }
        self.complete.retain(|p| files.contains(p));
        self.rejected.retain(|p| files.contains(p));
        let mut files: Vec<_> = files
            .into_iter()
            .filter(|p| !self.complete.contains(p))
            .collect();
        if let Some(cursor) = &self.cursor {
            let first = files.partition_point(|p| p <= cursor);
            files.rotate_left(first);
        }
        let mut scan = Scan::default();
        for p in files.into_iter().take(16) {
            self.cursor = Some(p.clone());
            let import = File::open(&p)
                .map(BufReader::new)
                .map_err(anyhow::Error::from)
                .and_then(|r| crate::archive::import_batches(r, &mut apply));
            match import {
                Ok(n) => {
                    self.rejected.remove(&p);
                    self.complete.insert(p);
                    scan.finished += 1;
                    scan.imported += n;
                }
                Err(e)
                    if e.chain().any(|cause| {
                        cause.is::<std::io::Error>() || cause.is::<rusqlite::Error>()
                    }) =>
                {
                    return Err(e)
                }
                Err(_) => {
                    self.rejected.insert(p);
                }
            }
        }
        scan.rejected = self.rejected.len();
        Ok(scan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_files_rotate_and_large_inputs_yield_bounded_batches() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let archive = Archive::init(&temp.path().join("a"), "lab")?;
        let dir = temp.path().join("drop");
        fs::create_dir(&dir)?;
        for i in 0..16 {
            fs::write(dir.join(format!("bad-{i}.jsonl")), "bad")?;
        }
        fs::write(dir.join("good.jsonl"), "{}\n".repeat(1025))?;
        let mut inbox = Inbox::open(&dir, &archive)?;
        let mut batches = Vec::new();
        let mut apply = |rows: Vec<Vec<u8>>| {
            if rows[0] == b"bad" {
                anyhow::bail!("rejected")
            };
            batches.push(rows.len());
            Ok(rows.len())
        };
        assert_eq!(inbox.scan_batches(&mut apply)?.rejected, 16);
        let scan = inbox.scan_batches(&mut apply)?;
        assert_eq!((scan.finished, scan.rejected, scan.imported), (1, 16, 1025));
        assert_eq!(batches, [512, 512, 1]);
        Ok(())
    }
}
