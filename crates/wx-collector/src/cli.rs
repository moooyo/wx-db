//! macOS WeChat 4.x & iOS Finder backup collector CLI (`wx-db-sync`).
use std::{
    io::{self, BufWriter, Write},
    path::PathBuf,
};

use anyhow::Result;
use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::wechat;

#[derive(Parser)]
#[command(
    name = "wx-db",
    about = "Read-only macOS WeChat 4.x & iOS backup collector and HTTPS/2 sync client"
)]
struct CollectorCli {
    #[command(subcommand)]
    cmd: CollectorRootCmd,
}

#[derive(Subcommand)]
enum CollectorRootCmd {
    /// macOS WeChat 4.2.1 & iOS Finder backup collector, diagnostics, and HTTPS/2 sync.
    Wechat {
        #[command(subcommand)]
        sub: WechatCmd,
    },
}

#[derive(Subcommand)]
pub enum WechatCmd {
    /// Save the user-supplied 64-hex WeChat database key into macOS Keychain.
    KeySet {
        #[arg(long)]
        account: String,
        /// Read key from stdin if omitted.
        #[arg(long)]
        hex: Option<String>,
    },
    /// Save the HTTPS sync bearer token (`WX_DB_SYNC_TOKEN`) into macOS Keychain.
    SyncTokenSet {
        /// Read token from stdin if omitted.
        #[arg(long)]
        token: Option<String>,
    },
    /// Read-only diagnostic verifying key validity, shard decryption, and media keys.
    Doctor {
        #[arg(long)]
        wechat_dir: PathBuf,
        #[arg(long)]
        account: String,
        #[arg(long)]
        wxid: String,
    },
    /// Standalone single-Mac collect directly into `--root` archive.db + objects/.
    #[cfg(feature = "local-store")]
    Collect {
        #[arg(long)]
        wechat_dir: PathBuf,
        #[arg(long)]
        account: String,
        #[arg(long)]
        wxid: String,
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        since: Option<i64>,
    },
    /// Mac -> Linux HTTPS/2 incremental sync (pure in-memory fast path + disk spillover recovery).
    Sync {
        #[arg(long)]
        wechat_dir: PathBuf,
        #[arg(long)]
        account: String,
        #[arg(long)]
        wxid: String,
        #[arg(long)]
        spool: PathBuf,
        /// Remote `wx-db` server base URL (or set `WX_DB_SERVER_URL`, e.g. `https://wx.example.com`).
        #[arg(long)]
        server: Option<String>,
        /// Sync bearer token (defaults to `WX_DB_SYNC_TOKEN` env var or macOS Keychain).
        #[arg(long)]
        sync_token: Option<String>,
        #[arg(long)]
        since: Option<i64>,
    },
    /// Zero-temp-file real-time WAL + media watcher (streams JSONL, or delivers over HTTPS/2 via memory-first spool when `--server` is set).
    Watch {
        #[arg(long)]
        wechat_dir: PathBuf,
        #[arg(long)]
        account: String,
        #[arg(long)]
        wxid: String,
        /// Optional local spool dir used for reading `source_batch` and disk spillover on outage/budget.
        #[arg(long)]
        spool: Option<PathBuf>,
        /// Optional remote `wx-db` server base URL (or set `WX_DB_SERVER_URL`) to enable HTTPS/2 streaming delivery.
        #[arg(long)]
        server: Option<String>,
        /// Sync bearer token (defaults to `WX_DB_SYNC_TOKEN` env var or macOS Keychain).
        #[arg(long)]
        sync_token: Option<String>,
        /// Maximum in-memory spool budget in MiB before spilling to disk (default 64 MiB).
        #[arg(long, default_value_t = 64)]
        max_mem_mb: usize,
        /// Continuous remote outage duration in seconds before spilling RAM to disk (default 60s).
        #[arg(long, default_value_t = 60)]
        spill_after_secs: u64,
        /// Normal RAM batching interval in seconds before pushing to remote (default 5s).
        #[arg(long, default_value_t = 5)]
        flush_secs: u64,
        /// WAL & pending-media poll interval in milliseconds (minimum 50ms).
        #[arg(long, default_value_t = 250)]
        poll_ms: u64,
        /// Stop cleanly after emitting this many events (omit to run until Ctrl-C / SIGTERM).
        #[arg(long)]
        max_events: Option<usize>,
        /// Merged periodic catch-up sync interval in seconds (`0` disables, default 1800s).
        #[arg(long, default_value_t = 1800)]
        sync_interval_secs: u64,
        /// Fallback safety poll interval in milliseconds when FSEvents/inotify watcher is active (default 30000ms).
        #[arg(long, default_value_t = 30_000)]
        idle_poll_ms: u64,
    },
    /// One-shot scan of local `msg/attach/**/Img/` and `msg/video/` to push any already-downloaded
    /// originals (`.dat`, `_h.dat`, `.mp4`) missing from or higher-resolution than the remote archive.
    ScanMediaUpgrades {
        #[arg(long)]
        wechat_dir: PathBuf,
        #[arg(long)]
        wxid: String,
        /// Remote `wx-db` server base URL (or set `WX_DB_SERVER_URL`).
        #[arg(long)]
        server: Option<String>,
        /// Sync bearer token (defaults to `WX_DB_SYNC_TOKEN` env var or macOS Keychain).
        #[arg(long)]
        sync_token: Option<String>,
        /// Optional inclusive `YYYY-MM` lower bound (e.g. `2026-12`).
        #[arg(long)]
        since_month: Option<String>,
        /// Report upgradeable matches without uploading blobs or committing records.
        #[arg(long)]
        dry_run: bool,
    },
    /// Read-only diagnostic inspecting an unencrypted iOS Finder backup for WeChat data.
    IosDoctor {
        #[arg(long)]
        backup_dir: PathBuf,
        #[arg(long)]
        wxid: String,
        #[arg(long)]
        dict_dir: Option<PathBuf>,
    },
    /// Standalone local import from an unencrypted iOS Finder backup into `--root`.
    #[cfg(feature = "local-store")]
    IosCollect {
        #[arg(long)]
        backup_dir: PathBuf,
        #[arg(long)]
        wxid: String,
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        dict_dir: Option<PathBuf>,
        #[arg(long)]
        since: Option<i64>,
        #[arg(long)]
        limit_tables: Option<usize>,
        #[arg(long)]
        force: bool,
    },
    /// Streaming, resumable Mac -> Linux HTTPS/2 import from an unencrypted iOS Finder backup.
    IosSync {
        #[arg(long)]
        backup_dir: PathBuf,
        #[arg(long)]
        wxid: String,
        #[arg(long)]
        spool: PathBuf,
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        sync_token: Option<String>,
        #[arg(long)]
        dict_dir: Option<PathBuf>,
        #[arg(long)]
        since: Option<i64>,
        #[arg(long, default_value_t = 512)]
        batch_mb: u64,
        #[arg(long, default_value_t = 20_000)]
        batch_records: usize,
        #[arg(long)]
        no_index: bool,
        #[arg(long)]
        force: bool,
    },
}

fn print_json<T: Serialize>(v: &T) -> Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, v)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

pub async fn run() -> Result<()> {
    let cli = CollectorCli::parse();
    match cli.cmd {
        CollectorRootCmd::Wechat { sub } => dispatch(sub, None).await,
    }
}

pub async fn dispatch(sub: WechatCmd, #[allow(unused)] archive_root: Option<&std::path::Path>) -> Result<()> {
    match sub {
        WechatCmd::KeySet { account, hex } => {
            let key_hex = match hex {
                Some(h) => h,
                None => {
                    let mut line = String::new();
                    io::stdin().read_line(&mut line)?;
                    line
                }
            };
            wechat::keychain::store_key(&account, &key_hex)?;
            print_json(&serde_json::json!({ "ok": true, "account": account }))
        }
        WechatCmd::SyncTokenSet { token } => {
            let tok = match token {
                Some(t) => t,
                None => {
                    let mut line = String::new();
                    io::stdin().read_line(&mut line)?;
                    line
                }
            };
            wechat::keychain::store_sync_token(&tok)?;
            print_json(&serde_json::json!({ "ok": true }))
        }
        WechatCmd::Doctor {
            wechat_dir,
            account,
            wxid,
        } => {
            let raw_key = wechat::keychain::load_key(&account)?;
            let rep = wechat::doctor(&wechat_dir, &wxid, &raw_key)?;
            print_json(&rep)
        }
        #[cfg(feature = "local-store")]
        WechatCmd::Collect {
            wechat_dir,
            account,
            wxid,
            state,
            since,
        } => {
            let root = archive_root.unwrap_or_else(|| std::path::Path::new("."));
            let raw_key = wechat::keychain::load_key(&account)?;
            let mut db = wx_store::ArchiveDb::open(root)?;
            let rep =
                wechat::collect_standalone(&wechat_dir, &wxid, &raw_key, &state, &mut db, since)?;
            print_json(&rep)
        }
        WechatCmd::Sync {
            wechat_dir,
            account,
            wxid,
            spool,
            server,
            sync_token,
            since,
        } => {
            let raw_key = wechat::keychain::load_key(&account)?;
            let server = server
                .or_else(|| std::env::var("WX_DB_SERVER_URL").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing server URL: pass --server <URL> or set WX_DB_SERVER_URL"
                    )
                })?;
            let resolved_token = wechat::keychain::resolve_sync_token(sync_token.as_deref());
            let rep = tokio::task::spawn_blocking(move || {
                wechat::sync_to_remote(
                    &wechat_dir,
                    &wxid,
                    &raw_key,
                    &spool,
                    &server,
                    &resolved_token,
                    since,
                )
            })
            .await??;
            print_json(&rep)
        }
        WechatCmd::Watch {
            wechat_dir,
            account,
            wxid,
            spool,
            server,
            sync_token,
            max_mem_mb,
            spill_after_secs,
            flush_secs,
            poll_ms,
            max_events,
            sync_interval_secs,
            idle_poll_ms,
        } => {
            let raw_key = wechat::keychain::load_key(&account)?;
            let server_url = server
                .or_else(|| std::env::var("WX_DB_SERVER_URL").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let resolved_token = if server_url.is_some() {
                wechat::keychain::resolve_sync_token(sync_token.as_deref())
            } else {
                String::new()
            };
            wechat::realtime::run_watch(wechat::realtime::WatchConfig {
                wechat_dir,
                wxid,
                raw_key,
                spool_dir: spool,
                server_url,
                sync_token: resolved_token,
                pure_memory_mode: true,
                max_mem_mb,
                spill_after_secs,
                flush_secs,
                poll_ms,
                max_events,
                sync_interval_secs,
                idle_poll_ms,
            })
            .await
        }
        WechatCmd::ScanMediaUpgrades {
            wechat_dir,
            wxid,
            server,
            sync_token,
            since_month,
            dry_run,
        } => {
            let server_url = server
                .or_else(|| std::env::var("WX_DB_SERVER_URL").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing --server URL (or WX_DB_SERVER_URL environment variable)"
                    )
                })?;
            let resolved_token = wechat::keychain::resolve_sync_token(sync_token.as_deref());
            let transport = wechat::spool::HttpSyncTransport::new(&server_url, &resolved_token)?;
            let rep = wechat::media_scan::scan_media_upgrades_async(
                &wechat::media_scan::MediaUpgradeScanOptions {
                    wechat_dir,
                    wxid,
                    since_month,
                    dry_run,
                },
                &transport,
            )
            .await?;
            print_json(&rep)
        }
        WechatCmd::IosDoctor {
            backup_dir,
            wxid,
            dict_dir,
        } => {
            let rep = wechat::ios::ios_doctor(&backup_dir, &wxid, dict_dir.as_deref())?;
            print_json(&rep)
        }
        #[cfg(feature = "local-store")]
        WechatCmd::IosCollect {
            backup_dir,
            wxid,
            state,
            dict_dir,
            since,
            limit_tables,
            force,
        } => {
            let root = archive_root.unwrap_or_else(|| std::path::Path::new("."));
            let mut db = wx_store::ArchiveDb::open(root)?;
            let rep = wechat::ios::ios_collect_standalone(
                &backup_dir,
                &wxid,
                &state,
                &mut db,
                dict_dir.as_deref(),
                since,
                limit_tables,
                force,
            )?;
            print_json(&rep)
        }
        WechatCmd::IosSync {
            backup_dir,
            wxid,
            spool,
            server,
            sync_token,
            dict_dir,
            since,
            batch_mb,
            batch_records,
            no_index,
            force,
        } => {
            let server = server
                .or_else(|| std::env::var("WX_DB_SERVER_URL").ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing server URL: pass --server <URL> or set WX_DB_SERVER_URL"
                    )
                })?;
            let resolved_token = wechat::keychain::resolve_sync_token(sync_token.as_deref());
            let rep = tokio::task::spawn_blocking(move || {
                wechat::ios::ios_sync_to_remote(
                    &backup_dir,
                    &wxid,
                    &spool,
                    &server,
                    &resolved_token,
                    dict_dir.as_deref(),
                    since,
                    batch_mb,
                    batch_records,
                    no_index,
                    force,
                )
            })
            .await??;
            print_json(&rep)
        }
    }
}
