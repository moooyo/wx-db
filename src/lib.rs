//! Archive inputs and replaceable views. No live source is required for replay.
#![forbid(unsafe_code)]
pub mod archive;
pub mod article;
pub mod article_search;
pub mod capacity;
pub mod catalog;
pub mod contacts;
pub mod custody;
pub mod delivery;
pub mod inbox;
pub mod journal;
#[cfg(feature = "ledger")]
pub use wx_ledger as ledger;
pub mod lexical;
pub mod media;
pub mod mhtml;
pub mod model;
pub mod protection;
mod provenance;
pub mod publication;
pub mod push;
pub mod recovery;
pub mod scrub;
pub mod search;
mod services;
pub mod snapshots;
pub mod suggestions;
pub mod transfer;
mod vault;
pub mod wal;

pub use archive::{Archive, Fact};
pub use catalog::Catalog;
