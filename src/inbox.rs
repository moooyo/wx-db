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
        })
    }
    pub fn scan(&mut self, archive: &mut Archive) -> Result<Scan> {
        let mut files = vec![];
        for entry in fs::read_dir(&self.path)? {
            let e = entry?;
            let p = e.path();
            if e.file_type()?.is_file()
                && p.extension().is_some_and(|x| x == "jsonl")
                && !self.complete.contains(&p)
            {
                files.push(p);
            }
        }
        files.sort();
        let mut scan = Scan::default();
        for p in files {
            let import = File::open(&p)
                .map(BufReader::new)
                .map_err(anyhow::Error::from)
                .and_then(|r| archive.import(r));
            match import {
                Ok(n) => {
                    self.complete.insert(p);
                    scan.finished += 1;
                    scan.imported += n;
                }
                Err(_) => scan.rejected += 1,
            }
            if scan.finished >= 16 {
                break;
            }
        }
        Ok(scan)
    }
}
