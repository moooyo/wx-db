use std::collections::HashSet;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use tokio::sync::watch;
use wx_collector::{
    build_enrichment_event, clone_and_decrypt_db, derive_v2_aes_key, detect_xor_key,
    discover_attach_variants, discover_wechat_accounts, read_uin_from_account_dir,
    run_collector_daemon, run_standalone_sync_loop, sync_account_to_evidence, ArchivePolicy,
    CollectorDaemonConfig, CollectorSpool, CryptoParams, DatDecryptOptions, HttpPusher, KeyStore,
    MacOsVisionOcrEnricher, MediaEnricher, PusherConfig, SaltKeyCache, SyncOptions,
    DEFAULT_FALLBACK_INTERVAL, DEFAULT_SPOOL_MAX_BYTES, DEFAULT_WATCH_DEBOUNCE,
};
use wx_core::{export_beancount, export_normalized_csv};
use wx_search::{SearchEngine, SearchMode, SearchRequest};
use wx_server::{
    build_router, build_unix_router, create_online_backup, run_mcp_stdio, serve_tcp,
    serve_unix_socket, AppState, LiveChangeNotification, McpScopeConfig, SecurityPolicy,
};
use wx_store::{AccountLayout, CoreStore, EvidenceStore, LedgerFilter, MediaCas};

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
    /// Run a one-shot three-phase lock-free sync (WeChat -> evidence.db -> core.db -> search/).
    Sync {
        #[arg(long)]
        account: String,
        #[arg(long)]
        wechat_root: Option<PathBuf>,
        #[arg(long, default_value = "local-mac")]
        device_id: String,
    },
    /// Run standalone all-in-one daemon (FSEvents live sync + HTTP/SSE Web UI + Unix Socket).
    Standalone {
        #[arg(long)]
        account: String,
        #[arg(long)]
        wechat_root: Option<PathBuf>,
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: SocketAddr,
        #[arg(long)]
        unix_socket: Option<PathBuf>,
        #[arg(long, env = "WX_DB_BEARER_TOKEN")]
        bearer_token: Option<String>,
        #[arg(long)]
        require_auth: bool,
        #[arg(long, default_value = "local-mac")]
        device_id: String,
    },
    /// Run decoupled two-stage Mac collector daemon (offline FSEvents spool + reliable HTTP pusher).
    Collector {
        #[arg(long)]
        account: String,
        #[arg(long)]
        target_url: String,
        #[arg(long, env = "WX_DB_BEARER_TOKEN")]
        bearer_token: Option<String>,
        #[arg(long)]
        wechat_root: Option<PathBuf>,
        #[arg(long)]
        spool_dir: Option<PathBuf>,
        #[arg(long, default_value = "local-mac")]
        device_id: String,
    },
    /// Search archived messages via Tantivy + quantized semantic RRF with full talker facets.
    Search {
        #[arg(long)]
        account: String,
        query: String,
        #[arg(long)]
        talker: Option<String>,
        /// Search mode: `lexical`, `semantic`, or `hybrid`.
        #[arg(long, default_value = "lexical")]
        mode: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        include_hidden: bool,
    },
    /// Build or refresh the int8 quantized conversation-chunk semantic index (`search/chunks.vec`).
    BuildSemantic {
        #[arg(long)]
        account: String,
    },
    /// Decode and archive WeChat `.dat` / `Rec/` / video media into deduplicated CAS (+ optional Vision OCR).
    ArchiveMedia {
        #[arg(long)]
        account: String,
        #[arg(long)]
        wechat_root: Option<PathBuf>,
        /// Policy: `selective` (default) or `full`.
        #[arg(long, default_value = "selective")]
        policy: String,
        #[arg(long, default_value_t = 500)]
        limit: usize,
        /// Run offline macOS Vision OCR on newly archived images and store as `media_enrichment`.
        #[arg(long)]
        ocr: bool,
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
    /// Import and reconcile a mobile-exported official WeChat billing CSV.
    ImportCsv {
        #[arg(long)]
        account: String,
        #[arg(long)]
        file: PathBuf,
    },
    /// Export the reconciled financial ledger as `beancount` or `csv`.
    Export {
        #[arg(long)]
        account: String,
        #[arg(long, default_value = "beancount")]
        format: String,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Start the hardened local/Linux HTTP + SSE + embedded Web UI + Unix Socket + Ingest server.
    Serve {
        #[arg(long)]
        account: String,
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: SocketAddr,
        /// Optional `0600` Unix Domain Socket path (e.g. `wx-db.sock`) for local CLI / MCP access.
        #[arg(long)]
        unix_socket: Option<PathBuf>,
        #[arg(long, env = "WX_DB_BEARER_TOKEN")]
        bearer_token: Option<String>,
        #[arg(long)]
        require_auth: bool,
    },
    /// Drain a local persistent collector spool once to a remote Linux `wx-db serve` instance.
    CollectorPush {
        #[arg(long)]
        account: String,
        #[arg(long)]
        target_url: String,
        #[arg(long, env = "WX_DB_BEARER_TOKEN")]
        bearer_token: Option<String>,
        #[arg(long)]
        spool_dir: Option<PathBuf>,
    },
    /// Run the native read-only Model Context Protocol (MCP) server over stdio.
    Mcp {
        #[arg(long)]
        account: String,
        #[arg(long = "allow-talker")]
        allowed_talkers: Vec<String>,
        #[arg(long)]
        no_redact: bool,
    },
    /// Create a consistent online SQLite backup (`evidence.db` + `core.db` + SHA-256 manifest, skipping `search/`).
    Backup {
        #[arg(long)]
        account: String,
        #[arg(long)]
        out_dir: PathBuf,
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

#[tokio::main]
async fn main() -> Result<()> {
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

            let sync_rep = sync_account_to_evidence(&target, &raw_key, &cache, &mut ev, &opts)?;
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
        Commands::Standalone {
            account,
            wechat_root,
            bind,
            unix_socket,
            bearer_token,
            require_auth,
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

            let enforce_auth = require_auth || !bind.ip().is_loopback();
            let policy = SecurityPolicy::local_default(bind.port(), bearer_token);
            let state = AppState::open(
                data_dir.clone(),
                target.account_wxid.clone(),
                policy,
                enforce_auth,
            )?;

            let sock_path = unix_socket.unwrap_or_else(|| data_dir.join("wx-db.sock"));
            let uds_app = build_unix_router(state.clone());
            tokio::spawn(async move {
                if let Err(e) = serve_unix_socket(&sock_path, uds_app).await {
                    eprintln!("Unix socket server error: {e}");
                }
            });

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let sync_state = state.clone();
            let db_storage_dir = target.db_storage_dir.clone();
            let sync_opts = SyncOptions {
                device_id,
                ..Default::default()
            };
            let cache = SaltKeyCache::new();
            tokio::spawn(async move {
                let res = run_standalone_sync_loop(
                    &db_storage_dir,
                    DEFAULT_WATCH_DEBOUNCE,
                    DEFAULT_FALLBACK_INTERVAL,
                    shutdown_rx,
                    move || {
                        let mut ev = sync_state.evidence.lock().unwrap();
                        let srep =
                            sync_account_to_evidence(&target, &raw_key, &cache, &mut ev, &sync_opts)?;
                        if srep.new_message_events > 0
                            || srep.hot_window_mutations > 0
                            || srep.contact_snapshots_written > 0
                        {
                            let mut core = sync_state.core.lock().unwrap();
                            let _ = core.project_all_from_evidence(&ev, 1000);
                            let search = sync_state.search.lock().unwrap();
                            let _ = search.sync_from_core(&core);
                            let epoch = core.db_epoch().unwrap_or_default();
                            let seq = core.latest_change_seq().unwrap_or(0);
                            let _ = sync_state.events_tx.send(LiveChangeNotification {
                                seq,
                                db_epoch: epoch,
                                kind: "message".to_string(),
                            });
                        }
                        Ok(())
                    },
                )
                .await;
                if let Err(e) = res {
                    eprintln!("Standalone sync loop exited with error: {e}");
                }
            });

            let app = build_router(state);
            let listener = tokio::net::TcpListener::bind(bind).await?;
            println!("wx-db standalone daemon running on http://{bind}/ (FSEvents live sync active)");
            tokio::select! {
                res = serve_tcp(listener, app) => { res?; }
                _ = tokio::signal::ctrl_c() => {
                    let _ = shutdown_tx.send(true);
                    println!("Shutting down standalone daemon cleanly.");
                }
            }
        }
        Commands::Collector {
            account,
            target_url,
            bearer_token,
            wechat_root,
            spool_dir,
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

            let account_id = target.account_wxid.clone();
            let cfg = CollectorDaemonConfig {
                account: target,
                raw_key,
                spool_dir: spool_dir.unwrap_or_else(|| data_dir.join("collector_spool")),
                spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
                watch_debounce: DEFAULT_WATCH_DEBOUNCE,
                fallback_interval: DEFAULT_FALLBACK_INTERVAL,
                pusher_poll_interval: Duration::from_secs(30),
                sync_options: SyncOptions {
                    device_id,
                    ..Default::default()
                },
                pusher_config: PusherConfig {
                    base_url: target_url.clone(),
                    account_wxid: account_id.clone(),
                    bearer_token,
                    batch_size: 200,
                    max_retries: 5,
                },
            };

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            println!("wx-db two-stage collector daemon active for '{account_id}' -> {target_url}");
            tokio::select! {
                res = run_collector_daemon(cfg, shutdown_rx) => { res?; }
                _ = tokio::signal::ctrl_c() => {
                    let _ = shutdown_tx.send(true);
                    println!("Shutting down collector daemon cleanly.");
                }
            }
        }
        Commands::Search {
            account,
            query,
            talker,
            mode,
            limit,
            include_hidden,
        } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            let core = CoreStore::open(&layout.core_db, &account)?;
            let engine = SearchEngine::open(&layout.search_dir)?;
            let search_mode = match mode.as_str() {
                "semantic" => SearchMode::Semantic,
                "hybrid" => SearchMode::Hybrid,
                _ => SearchMode::Lexical,
            };
            let res = engine.search_with_mode(
                &core,
                &SearchRequest {
                    query,
                    talker,
                    limit,
                    include_hidden,
                    ..Default::default()
                },
                search_mode,
            )?;

            println!("Total hits: {} (mode={mode})", res.total_hits);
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
        Commands::BuildSemantic { account } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            let core = CoreStore::open(&layout.core_db, &account)?;
            let engine = SearchEngine::open(&layout.search_dir)?;
            let chunks = engine.build_semantic_index(&core)?;
            println!(
                "Built int8 quantized semantic index for '{account}': {chunks} conversation chunks"
            );
        }
        Commands::ArchiveMedia {
            account,
            wechat_root,
            policy,
            limit,
            ocr,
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

            let layout = AccountLayout::for_account(&data_dir, &target.account_wxid);
            layout.ensure_initialized()?;
            let cas = MediaCas::new(layout.media_dir.clone());

            let attach_dir = target.root_dir.join("msg/attach");
            let xor_key = detect_xor_key(&attach_dir);
            let v2_aes_key = read_uin_from_account_dir(&target.root_dir)
                .ok()
                .map(|uin| derive_v2_aes_key(&uin, &target.account_wxid));
            let dat_opts = DatDecryptOptions {
                v2_aes_key,
                xor_key,
            };

            let archive_policy = match policy.as_str() {
                "full" => ArchivePolicy::FullArchive,
                _ => ArchivePolicy::default(),
            };
            let variants =
                discover_attach_variants(&target.root_dir, archive_policy, &dat_opts, &cas, limit)?;
            let newly = variants.iter().filter(|v| v.newly_archived).count();
            println!(
                "Media CAS archival for '{}': {} variants processed ({} newly archived)",
                target.account_wxid,
                variants.len(),
                newly
            );

            if ocr {
                let enricher = MacOsVisionOcrEnricher::default();
                let mut ev = EvidenceStore::open(&layout.evidence_db)?;
                let mut core = CoreStore::open(&layout.core_db, &target.account_wxid)?;
                let mut ocr_written = 0usize;
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                for v in variants.iter().filter(|v| v.mime_type.starts_with("image/")) {
                    let abs = cas.abs_path(&v.cas_rel_path);
                    if let Ok(Some(env)) = enricher.enrich(&target.account_wxid, &v.sha256, &abs) {
                        let event = build_enrichment_event(&env, "local-mac", now)?;
                        let (ins, _) = ev.append_events(&[event])?;
                        ocr_written += ins;
                    }
                }
                if ocr_written > 0 {
                    let _ = core.project_all_from_evidence(&ev, 500)?;
                }
                println!("Vision OCR enrichments recorded: {ocr_written}");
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
        Commands::ImportCsv { account, file } => {
            let bytes = fs::read(&file)
                .with_context(|| format!("failed to read CSV {}", file.display()))?;
            let filename = file
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("official_billing.csv");
            let layout = AccountLayout::for_account(&data_dir, &account);
            layout.ensure_initialized()?;
            let mut ev = EvidenceStore::open(&layout.evidence_db)?;
            let mut core = CoreStore::open(&layout.core_db, &account)?;
            let rep = core.import_official_csv(&mut ev, filename, &bytes)?;
            println!(
                "Imported '{}' (sha256={}): {} rows parsed, {} new events appended, {} projected",
                rep.filename,
                &rep.file_sha256[..12],
                rep.rows_parsed,
                rep.events_appended,
                rep.events_projected
            );
        }
        Commands::Export {
            account,
            format,
            output,
        } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            let core = CoreStore::open(&layout.core_db, &account)?;
            let rows = core.export_ledger_rows(&LedgerFilter::default())?;
            let content = match format.as_str() {
                "beancount" => export_beancount(&rows),
                "csv" => export_normalized_csv(&rows),
                other => bail!("unsupported export format '{other}' (use 'beancount' or 'csv')"),
            };
            if let Some(path) = output {
                fs::write(&path, content)?;
                println!(
                    "Exported {} transactions ({format}) to {}",
                    rows.len(),
                    path.display()
                );
            } else {
                print!("{content}");
            }
        }
        Commands::Serve {
            account,
            bind,
            unix_socket,
            bearer_token,
            require_auth,
        } => {
            let enforce_auth = require_auth || !bind.ip().is_loopback();
            if enforce_auth && !bind.ip().is_loopback() && bearer_token.is_none() {
                bail!("refusing to bind non-loopback address {bind} without --bearer-token");
            }
            let policy = SecurityPolicy::local_default(bind.port(), bearer_token);
            let boot_url = if enforce_auth {
                let tok = policy.issue_bootstrap_token();
                Some(format!("http://{bind}/auth/bootstrap?token={tok}"))
            } else {
                None
            };
            let state = AppState::open(data_dir, account.clone(), policy, enforce_auth)?;

            if let Some(sock_path) = unix_socket {
                let uds_app = build_unix_router(state.clone());
                let p_display = sock_path.display().to_string();
                tokio::spawn(async move {
                    if let Err(e) = serve_unix_socket(&sock_path, uds_app).await {
                        eprintln!("Unix socket server error: {e}");
                    }
                });
                println!("Unix Domain Socket active at {p_display} (mode 0600)");
            }

            let app = build_router(state);
            let listener = tokio::net::TcpListener::bind(bind).await?;
            println!("wx-db server listening on http://{bind} (account={account})");
            if let Some(url) = boot_url {
                println!("One-time Web UI sign-in URL: {url}");
            } else {
                println!("Web UI ready at http://{bind}/");
            }
            serve_tcp(listener, app).await?;
        }
        Commands::CollectorPush {
            account,
            target_url,
            bearer_token,
            spool_dir,
        } => {
            let sdir = spool_dir.unwrap_or_else(|| data_dir.join("collector_spool"));
            let mut spool = CollectorSpool::open(&sdir, DEFAULT_SPOOL_MAX_BYTES)?;
            let pusher = HttpPusher::new(PusherConfig {
                base_url: target_url,
                account_wxid: account,
                bearer_token,
                batch_size: 200,
                max_retries: 5,
            })?;
            let report = pusher.drain_once(&mut spool).await?;
            println!(
                "Collector push complete: {} media uploaded, {} media deduped, {} events pushed ({} inserted, server_seq={})",
                report.media_uploaded,
                report.media_deduped,
                report.events_pushed,
                report.events_inserted,
                report.latest_evidence_seq
            );
        }
        Commands::Mcp {
            account,
            allowed_talkers,
            no_redact,
        } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            let core = CoreStore::open(&layout.core_db, &account)?;
            let search = SearchEngine::open(&layout.search_dir)?;
            let scope = McpScopeConfig {
                allowed_talkers: (!allowed_talkers.is_empty())
                    .then(|| allowed_talkers.into_iter().collect::<HashSet<_>>()),
                enable_redaction: !no_redact,
                ..Default::default()
            };
            run_mcp_stdio(&core, &search, &scope)?;
        }
        Commands::Backup { account, out_dir } => {
            let layout = AccountLayout::for_account(&data_dir, &account);
            let manifest = create_online_backup(&layout, &account, &out_dir)?;
            println!(
                "Created consistent online backup at {} ({} DB files, search/ skipped):",
                out_dir.display(),
                manifest.files.len()
            );
            for f in manifest.files {
                println!(
                    "  {} ({} bytes, sha256={})",
                    f.name,
                    f.byte_size,
                    &f.sha256[..16]
                );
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
