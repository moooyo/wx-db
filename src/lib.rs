//! Local-first single-owner personal archive (`archive.db` + `objects/` + unified Tantivy).
#![forbid(unsafe_code)]

pub mod article;
pub mod contacts;
pub mod db;
pub mod lexical;
pub mod media_http;
pub mod mhtml;
pub mod objects;
pub mod search;

#[cfg(feature = "ledger")]
pub use wx_ledger as ledger;

pub use db::{ArchiveDb, ArchivePaths, IngestRecord};
