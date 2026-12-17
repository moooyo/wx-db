//! Shared wire types, sync framing protocol, magic-byte sniffers, and pure WeChat XML parsers.
//!
//! Zero database, HTTP server, search engine, or platform-collector dependencies so both
//! `wx-server` (Linux) and `wx-collector` (macOS/iOS) can share one clean unidirectional foundation.
#![forbid(unsafe_code)]

pub mod push;
pub mod rich;
pub mod sniff;
pub mod sync_wire;
pub mod wire;

pub use wire::*;
