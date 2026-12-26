//! HTTP/2 archive web server, media derivatives, article capture, AI enrichment, and emoticon CDN fetcher.
#![forbid(unsafe_code)]

pub mod articles;
pub mod cli;
pub mod embed;
pub mod emoticons;
pub mod enrich;
pub mod media;
pub mod media_http;
pub mod net_guard;
pub mod web;

pub use wx_protocol as protocol;
pub use wx_store::{contacts, db, lexical, objects, search, vector};
#[cfg(feature = "ledger")]
pub use wx_ledger as ledger;
