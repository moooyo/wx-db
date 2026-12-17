//! Read-only macOS WeChat 4.x and iOS Finder backup collector + HTTPS/2 sync client.
#![forbid(unsafe_code)]

pub mod cli;
pub mod wechat;

pub use wx_protocol as protocol;
