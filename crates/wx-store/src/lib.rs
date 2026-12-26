//! Authoritative SQLite archive storage (`archive.db`), content-addressed blob store (`objects/`),
//! contact pinyin index, and Tantivy lexical search engine.
#![forbid(unsafe_code)]

pub mod contacts;
pub mod db;
pub mod lexical;
pub mod objects;
pub mod search;
pub mod vector;

pub use wx_protocol as protocol;
#[cfg(feature = "ledger")]
pub use wx_ledger as ledger;

pub use db::{ArchiveDb, ArchivePaths, IngestRecord};
