//! All-in-one development CLI composing `wx-server` and `wx-collector`.
//!
//! Production deployments build platform-focused binaries directly:
//! - Linux server: `cargo build --release -p wx-server --bin wx-db-server`
//! - macOS sync:   `cargo build --release -p wx-collector --bin wx-db-sync`
#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "wx-db",
    about = "Local-first single-owner personal WeChat archive"
)]
struct Cli {
    /// Archive root directory containing `archive.db` and `objects/`.
    #[arg(long, global = true, default_value = ".")]
    root: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// macOS WeChat 4.2.1 & iOS Finder backup collector, diagnostics, and HTTPS/2 sync.
    Wechat {
        #[command(subcommand)]
        sub: wx_collector::cli::WechatCmd,
    },
    #[command(flatten)]
    Server(wx_server::cli::ServerCmd),
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Wechat { sub } => wx_collector::cli::dispatch(sub, Some(&cli.root)).await,
        Cmd::Server(cmd) => wx_server::cli::dispatch(&cli.root, cmd).await,
    }
}
