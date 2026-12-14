use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use wx_collector::{
    clone_and_decrypt_db, discover_wechat_accounts, CryptoParams, KeyStore, SaltKeyCache,
};
use wx_store::{AccountLayout, CoreStore, EvidenceStore};

#[derive(Parser)]
#[command(
    name = "wx-db",
    version,
    about = "Personal lifetime WeChat archive, financial ledger & hybrid search engine"
)]
struct Cli {
    /// Override base data directory (default: ~/Library/Application Support/wx-db on macOS).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Manage user-supplied WeChat database keys.
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// Initialize the 3+1 storage layout (evidence.db, core.db, search/, media/) for an account.
    Init {
        #[arg(long)]
        account: String,
    },
    /// Discover local macOS WeChat 4.x accounts and classify db_storage shards (read-only).
    InspectWechat {
        /// Optional path to xwechat_files root.
        #[arg(long)]
        wechat_root: Option<PathBuf>,
    },
    /// Clone and verify decryption of a single WeChat database using the configured key.
    VerifyDecrypt {
        #[arg(long)]
        account: String,
        #[arg(long)]
        db: PathBuf,
    },
    /// Run integrity and watermark diagnostics on an account's archive databases.
    Doctor {
        #[arg(long)]
        account: String,
    },
}

#[derive(Subcommand)]
enum KeyAction {
    /// Save a 64-character hex WeChat database key for an account (stored with mode 0600).
    Set {
        #[arg(long)]
        account: String,
        #[arg(long)]
        hex: String,
    },
    /// Check whether a valid key is configured for an account (never prints the key).
    Status {
        #[arg(long)]
        account: String,
    },
}

fn default_data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wx-db")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let data_dir = cli.data_dir.unwrap_or_else(default_data_dir);

    match cli.command {
        Commands::Key { action } => match action {
            KeyAction::Set { account, hex } => {
                let ks = KeyStore::new(data_dir.join("keys"));
                let path = ks
                    .set_hex_key(&account, &hex)
                    .context("failed to store WeChat database key")?;
                println!("Saved 32-byte key for account '{account}' at {}", path.display());
            }
            KeyAction::Status { account } => {
                let ks = KeyStore::new(data_dir.join("keys"));
                match ks.get_key(&account) {
                    Ok(_) => println!("Key configured and valid (32 bytes) for '{account}'."),
                    Err(e) => println!("Key not ready for '{account}': {e}"),
                }
            }
        },
        Commands::Init { account } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            layout.ensure_initialized()?;
            let _ev = EvidenceStore::open(&layout.evidence_db)?;
            let _core = CoreStore::open(&layout.core_db, &account)?;
            println!("Initialized 3+1 archive at {}", layout.root.display());
            println!("  evidence.db : {}", layout.evidence_db.display());
            println!("  core.db     : {}", layout.core_db.display());
            println!("  search/     : {}", layout.search_dir.display());
            println!("  media/      : {}", layout.media_dir.display());
        }
        Commands::InspectWechat { wechat_root } => {
            let root = wechat_root
                .or_else(wx_collector::wechat_reader::default_macos_xwechat_root)
                .context("could not determine default WeChat xwechat_files directory")?;
            let accounts = discover_wechat_accounts(&root)?;
            if accounts.is_empty() {
                println!("No WeChat 4.x accounts found under {}", root.display());
                return Ok(());
            }
            for acct in accounts {
                println!(
                    "Account: {} (dir: {}, {} databases)",
                    acct.account_wxid,
                    acct.dir_name,
                    acct.dbs.len()
                );
                for db in acct.dbs {
                    println!(
                        "  [{:?}] {} ({} KB, wal {} KB)",
                        db.category,
                        db.rel_path,
                        db.size_bytes / 1024,
                        db.wal_size_bytes / 1024
                    );
                }
            }
        }
        Commands::VerifyDecrypt { account, db } => {
            let ks = KeyStore::new(data_dir.join("keys"));
            let raw_key = ks
                .get_key(&account)
                .context("configure your key first with `wx-db key set` or WX_DB_WECHAT_KEY")?;
            let cache = SaltKeyCache::new();
            let snap = clone_and_decrypt_db(&db, &raw_key, &cache, &CryptoParams::MACOS_4_X)
                .with_context(|| format!("failed to snapshot & decrypt {}", db.display()))?;
            let conn = snap.open_readonly()?;
            let table_count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
                [],
                |r| r.get(0),
            )?;
            println!(
                "Verified OK: {} ({} WAL frames patched, {} tables readable)",
                db.display(),
                snap.wal_frames_patched,
                table_count
            );
        }
        Commands::Doctor { account } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            let ev = EvidenceStore::open(&layout.evidence_db)?;
            let core = CoreStore::open(&layout.core_db, &account)?;
            let ev_ok = ev.quick_integrity_check()?;
            let ev_latest = ev.latest_seq()?;
            let ev_total = ev.total_events()?;
            let rep = core.doctor_report()?;

            println!("=== wx-db doctor ({account}) ===");
            println!(
                "evidence.db : integrity={} events={} latest_seq={}",
                if ev_ok { "OK" } else { "FAILED" },
                ev_total,
                ev_latest
            );
            println!(
                "core.db     : integrity={} epoch={} last_evidence_seq={} messages={} sessions={} change_seq={} pending_dlq={}",
                if rep.integrity_ok { "OK" } else { "FAILED" },
                rep.db_epoch,
                rep.last_evidence_seq,
                rep.message_count,
                rep.session_count,
                rep.change_log_latest_seq,
                rep.pending_dlq_count
            );
            let lag = ev_latest - rep.last_evidence_seq;
            println!("projection  : lag={lag} events");
        }
    }

    Ok(())
}
