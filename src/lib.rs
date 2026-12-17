//! Umbrella facade composing `wx-protocol`, `wx-store`, `wx-server`, and `wx-collector`.
//!
//! Production deployments build focused platform binaries directly:
//! - Linux archive server: `cargo build --release -p wx-server --bin wx-db-server`
//! - macOS collector app:  `cargo build --release -p wx-collector --bin wx-db-sync`
#![forbid(unsafe_code)]

pub use wx_collector::wechat;
pub use wx_protocol as protocol;
pub use wx_server::{articles, emoticons, enrich, media, media_http, net_guard, web};
pub use wx_store::{contacts, db, lexical, objects, search};

#[cfg(feature = "ledger")]
pub use wx_ledger as ledger;

pub use wx_store::{ArchiveDb, ArchivePaths, IngestRecord};
