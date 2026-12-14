use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use wx_collector::{
    clone_and_decrypt_db, discover_wechat_accounts, sync_account_to_evidence, CryptoParams,
    KeyStore, SaltKeyCache, SyncOptions,
};
use wx_search::{SearchEngine, SearchRequest};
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
    /// Run three-phase lock-free sync (WeChat -> evidence.db -> core.db -> Tantivy search/).
    Sync {
        #[arg(long)]
        account: String,
        #[arg(long)]
        wechat_root: Option<PathBuf>,
        #[arg(long, default_value = "local-mac")]
        device_id: String,
    },
    /// Search archived messages via Tantivy with full-dataset talker facets & exact highlights.
    Search {
        #[arg(long)]
        account: String,
        /// Query string (supports `in:<talker>`, `from:<sender>`, `type:<pay|text|...>`, `has:forwarded`).
        query: String,
        #[arg(long)]
        talker: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        include_hidden: bool,
    },
    /// Fetch ±N surrounding context messages around a message ID.
    Context {
        #[arg(long)]
        account: String,
        #[arg(long)]
        message_id: i64,
        #[arg(long, default_value_t = 15)]
        before: usize,
        #[arg(long, default_value_t = 15)]
        after: usize,
    },
    /// Out-of-band atomic rebuild of `search/` from `core.db`.
    RebuildSearch {
        #[arg(long)]
        account: String,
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
                println!(
                    "Saved 32-byte key for account '{account}' at {}",
                    path.display()
                );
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
            let _search = SearchEngine::open(&layout.search_dir)?;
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
        Commands::Sync {
            account,
            wechat_root,
            device_id,
        } => {
            let root = wechat_root
                .or_else(wx_collector::wechat_reader::default_macos_xwechat_root)
                .context("could not determine default WeChat xwechat_files directory")?;
            let accounts = discover_wechat_accounts(&root)?;
            let target = accounts
                .into_iter()
                .find(|a| a.account_wxid == account || a.dir_name == account)
                .with_context(|| {
                    format!("account '{account}' not found under {}", root.display())
                })?;

            let ks = KeyStore::new(data_dir.join("keys"));
            let raw_key = ks
                .get_key(&target.account_wxid)
                .context("configure your key first with `wx-db key set` or WX_DB_WECHAT_KEY")?;

            let layout = AccountLayout::for_account(&data_dir, &target.account_wxid);
            layout.ensure_initialized()?;
            let mut ev = EvidenceStore::open(&layout.evidence_db)?;
            let mut core = CoreStore::open(&layout.core_db, &target.account_wxid)?;
            let search = SearchEngine::open(&layout.search_dir)?;

            let cache = SaltKeyCache::new();
            let opts = SyncOptions {
                device_id,
                ..Default::default()
            };

            let sync_rep =
                sync_account_to_evidence(&target, &raw_key, &cache, &mut ev, &opts)?;
            let proj_rep = core.project_all_from_evidence(&ev, 1000)?;
            let idx_rep = search.sync_from_core(&core)?;

            println!("Sync complete for '{}':", target.account_wxid);
            println!(
                "  evidence.db : {} shards, {} tables, +{} new msgs, +{} hot-window mutations, {} shrink warnings",
                sync_rep.shards_scanned,
                sync_rep.tables_scanned,
                sync_rep.new_message_events,
                sync_rep.hot_window_mutations,
                sync_rep.storage_shrink_warnings
            );
            println!(
                "  core.db     : +{} inserted, {} revised, {} contacts (evidence_seq={})",
                proj_rep.messages_inserted,
                proj_rep.messages_revised,
                proj_rep.contacts_upserted,
                proj_rep.last_evidence_seq
            );
            println!(
                "  search/     : {} docs indexed (change_seq={})",
                idx_rep.docs_indexed, idx_rep.last_change_seq
            );
        }
        Commands::Search {
            account,
            query,
            talker,
            limit,
            include_hidden,
        } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            let core = CoreStore::open(&layout.core_db, &account)?;
            let engine = SearchEngine::open(&layout.search_dir)?;
            let res = engine.search(
                &core,
                &SearchRequest {
                    query,
                    talker,
                    limit,
                    include_hidden,
                    ..Default::default()
                },
            )?;

            println!("Total hits: {}", res.total_hits);
            if !res.facets_by_talker.is_empty() {
                println!("Facets by talker (top 10):");
                for f in res.facets_by_talker.iter().take(10) {
                    println!("  {:<28} {}", f.talker, f.count);
                }
            }
            println!("Hits ({}):", res.hits.len());
            for h in res.hits {
                let snippet: String = h
                    .snippet
                    .iter()
                    .map(|s| {
                        if s.hit {
                            format!("[{}]", s.text)
                        } else {
                            s.text.clone()
                        }
                    })
                    .collect();
                let tag = if h.revoked_at.is_some() {
                    " [RECALLED]"
                } else {
                    ""
                };
                println!(
                    "  #{} ({}:{}) talker={} ts={}{}\n    {}",
                    h.message_id, h.hit_kind, h.target_ref, h.talker, h.create_time, tag, snippet
                );
            }
        }
        Commands::Context {
            account,
            message_id,
            before,
            after,
        } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            let core = CoreStore::open(&layout.core_db, &account)?;
            let Some(ctx) = core.fetch_context_window(message_id, before, after)? else {
                bail!("message id {message_id} not found");
            };
            println!(
                "Context for talker={} (anchor=#{} at index {}/{})",
                ctx.talker,
                ctx.anchor_message_id,
                ctx.anchor_index + 1,
                ctx.messages.len()
            );
            for (idx, m) in ctx.messages.iter().enumerate() {
                let marker = if idx == ctx.anchor_index { ">>" } else { "  " };
                let recalled = if m.revoked_at.is_some() {
                    " [RECALLED]"
                } else {
                    ""
                };
                println!(
                    "{marker} #{} [ts={} sender={}]{}: {}",
                    m.id, m.create_time, m.sender, recalled, m.display_text
                );
                for sub in &m.forwarded_items {
                    println!(
                        "       └─ [fwd #{}] {}: {}",
                        sub.item_id,
                        sub.original_sender.as_deref().unwrap_or("?"),
                        sub.display_text
                    );
                }
            }
        }
        Commands::RebuildSearch { account } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            let core = CoreStore::open(&layout.core_db, &account)?;
            let summary = SearchEngine::rebuild_from_core(&layout.search_dir, &core)?;
            println!(
                "Atomically rebuilt search/ for '{account}': {} docs (change_seq={})",
                summary.docs_indexed, summary.last_change_seq
            );
        }
        Commands::Doctor { account } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            let ev = EvidenceStore::open(&layout.evidence_db)?;
            let core = CoreStore::open(&layout.core_db, &account)?;
            let search = SearchEngine::open(&layout.search_dir)?;
            let ev_ok = ev.quick_integrity_check()?;
            let ev_latest = ev.latest_seq()?;
            let ev_total = ev.total_events()?;
            let rep = core.doctor_report()?;
            let idx_seq = search.read_state().map(|s| s.last_change_seq).unwrap_or(0);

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
            println!(
                "search/     : last_change_seq={} lag={} changes",
                idx_seq,
                rep.change_log_latest_seq - idx_seq
            );
            println!(
                "projection  : lag={} events",
                ev_latest - rep.last_evidence_seq
            );
        }
    }

    Ok(())
}
