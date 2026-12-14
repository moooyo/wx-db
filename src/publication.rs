//! A candidate generation is invisible until all three views have been built.
use crate::{archive::ArchiveReader, contacts::Names, search::Search, Archive, Catalog};
use anyhow::{ensure, Result};

pub struct Candidate {
    catalog: Catalog,
    search: Search,
    names: Names,
}

impl Candidate {
    /// May run on another thread. Read facts up to an immutable sequence cut;
    /// no transaction on the writer connection is held during construction.
    pub fn build(reader: ArchiveReader) -> Result<Self> {
        let archive = &reader.0;
        let catalog = Catalog::stage(archive)?;
        let search = Search::open(archive, &catalog)?;
        let names = catalog.name_index()?;
        Ok(Self {
            catalog,
            search,
            names,
        })
    }

    /// The owner calls this between input batches. Keep the old view available
    /// until this returns, including on every failure before pointer replacement.
    pub fn publish(mut self, archive: &Archive) -> Result<(Catalog, Search, Names)> {
        let old = self.catalog.health()?;
        self.catalog.advance(archive)?;
        self.search.sync(&self.catalog)?;
        let health = self.catalog.health()?;
        if old.names != health.names {
            self.names = self.catalog.name_index()?;
        }
        let check: String = self
            .catalog
            .db
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        let skipped: i64 = self
            .catalog
            .db
            .query_row("SELECT count(*) FROM skipped", [], |r| r.get(0))?;
        ensure!(
            check == "ok"
                && health.changes as u64 == self.search.seq()
                && self.search.document_count() == (health.messages - skipped) as u64,
            "inconsistent staged generation"
        );
        self.catalog.activate(archive)?;
        Ok((self.catalog, self.search, self.names))
    }
}
