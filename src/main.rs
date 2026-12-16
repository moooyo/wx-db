#![forbid(unsafe_code)]

use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Write},
    net::SocketAddr,
    path::PathBuf,
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;

use wx_db::{
    articles::{
        fetch::{self as article_fetch, FetchPolicy},
        import as article_import,
    },
    contacts::ContactIndex,
    db::{ArchiveDb, IngestRecord},
    enrich::{self, EnrichOptions},
    objects,
    search::{self, ArticleSearchQuery, MessageSearchQuery},
    web, wechat,
};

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
    /// Initialize a fresh archive root.
    Init {
        #[arg(long)]
        account: String,
    },
    /// Ingest JSONL records from stdin (or a file path) with monotonic upsert and incremental index sync.
    Ingest {
        /// Input JSONL path (reads stdin when omitted or `-`).
        input: Option<PathBuf>,
        /// Skip incremental Tantivy indexing after SQLite commit (run `wx-db rebuild` after bulk imports).
        #[arg(long)]
        no_index: bool,
    },
    /// Archive an original billing CSV into `objects/` and `statements`.
    ImportCsv {
        input: PathBuf,
        #[arg(long, default_value = "wechat_pay_csv")]
        source: String,
        #[arg(long)]
        period_start: Option<i64>,
        #[arg(long)]
        period_end: Option<i64>,
        #[arg(long)]
        note: Option<String>,
    },
    /// Import a user-saved `.html` or `.mhtml` official-account article offline.
    ImportHtml {
        input: PathBuf,
        #[arg(long)]
        mhtml: bool,
        #[arg(long)]
        publisher: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Fetch pending/partial official-account articles politely from allowlisted WeChat hosts.
    FetchArticles {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long, default_value_t = 2000)]
        min_delay_ms: u64,
        #[arg(long, default_value_t = 5000)]
        max_delay_ms: u64,
    },
    /// Download archived emoticon originals politely from allowlisted WeChat CDN hosts into `objects/`.
    FetchEmoticons {
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long, default_value_t = 150)]
        delay_ms: u64,
        /// Also harvest `<emoji cdnurl=...>` from archived `msg_type=47` chat messages before fetching.
        #[arg(long)]
        seed_from_messages: bool,
    },
    /// macOS WeChat 4.2.1 read-only collector, diagnostics, and SSH/rsync sync.
    Wechat {
        #[command(subcommand)]
        sub: WechatCmd,
    },
    /// Run optional decoupled OCR or Whisper speech transcription via external CLI or local HTTP.
    Enrich {
        /// `ocr` or `transcript`.
        #[arg(long)]
        kind: String,
        /// External CLI template (use `{file}` placeholder, e.g. `whisper-cli --output-json {file}`).
        #[arg(long)]
        cmd: Option<String>,
        /// Local HTTP endpoint accepting raw file bytes and returning `{text, segments}`.
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long, default_value = "external")]
        model: String,
        #[arg(long)]
        since: Option<i64>,
        #[arg(long)]
        room: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        force: bool,
        /// Retry only previously failed (`err:...`) blobs from `enrich_attempts`.
        #[arg(long, conflicts_with = "force")]
        retry_errors: bool,
        /// Retry previously `empty` blobs recorded with a different (or NULL) model than `--model`.
        #[arg(long, conflicts_with = "force")]
        retry_stale_empty: bool,
        #[arg(long, default_value_t = wx_db::db::DEFAULT_OCR_MIN_BYTES as u64)]
        min_bytes: u64,
        /// Number of concurrent decode + inference requests (1..=32).
        #[arg(short = 'j', long, default_value_t = 4)]
        concurrency: usize,
        /// Write enrichments to SQLite only without updating Tantivy (run `wx-db rebuild` after bulk backfill).
        #[arg(long)]
        no_index: bool,
    },
    /// Start the HTTP/2 backend server: Web UI, read API, and `/api/sync/*` ingestion API.
    Web {
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: SocketAddr,
        /// Web API token (or set `WX_DB_API_TOKEN`) required on `/api/*` and `/blob/*` routes.
        #[arg(long)]
        token: Option<String>,
        /// Independent least-privilege sync token (or set `WX_DB_SYNC_TOKEN`) required on `/api/sync/*` routes.
        #[arg(long)]
        sync_token: Option<String>,
        /// Explicitly disable token authentication (for local loopback debugging only).
        #[arg(long)]
        no_auth: bool,
    },
    /// Search archived chat messages via the unified Tantivy index.
    Search {
        text: String,
        #[arg(long)]
        room: Option<String>,
        #[arg(long)]
        sender: Option<String>,
        #[arg(long)]
        after: Option<i64>,
        #[arg(long)]
        before: Option<i64>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        has_image: bool,
        #[arg(long)]
        same_image: bool,
        #[arg(long)]
        exclude: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        relevance: bool,
    },
    /// Search captured official-account articles via the unified Tantivy index.
    ArticleSearch {
        text: String,
        #[arg(long)]
        publisher: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        relevance: bool,
    },
    /// Show conversation context around a message ID.
    Context {
        message_id: i64,
        #[arg(long, default_value_t = 20)]
        before: usize,
        #[arg(long, default_value_t = 20)]
        after: usize,
    },
    /// Search contacts and historical aliases (literal, full pinyin, initials).
    Contacts {
        query: String,
        #[arg(long)]
        room: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Attach or clear an owner note / tags on a message or article.
    Annotate {
        #[arg(long, default_value = "message")]
        kind: String,
        id: i64,
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        clear_note: bool,
        #[arg(long)]
        tag: Vec<String>,
    },
    /// Export a consistent portable SQLite snapshot (and optional corrupt exclude list for Restic).
    Snapshot {
        dest: PathBuf,
        #[arg(long)]
        corrupt_exclude: Option<PathBuf>,
    },
    /// Verify SHA-256 integrity of every present blob in `objects/`.
    Verify,
    /// Replace a missing or damaged blob with a verified copy from backup.
    Repair { replacement: PathBuf },
    /// Delete a blob's physical bytes while keeping message text (`blobs.status = 'purged'`).
    PurgeBlob {
        sha256: String,
        #[arg(long, default_value = "owner purge")]
        reason: String,
        #[arg(long)]
        block_rescan: bool,
    },
    /// Completely erase a message or article and any newly unreferenced blobs.
    PurgeRecord {
        #[arg(long, default_value = "message")]
        kind: String,
        id: i64,
        #[arg(long)]
        block_rescan: bool,
        #[arg(long)]
        vacuum: bool,
    },
    /// Rebuild `views/tantivy` offline and atomically swap the active symlink.
    Rebuild,
    /// Re-parse existing archived rich XML messages (stickers, video channels, mini-programs, etc.) into readable text.
    ReparseMessages {
        /// Restrict reparsing strictly to `(49, 19)` merged-forward records (skips other types and MIME/URL repairs).
        #[arg(long, conflicts_with_all = ["only_system", "only_malformed"])]
        only_forwards: bool,
        /// Restrict reparsing strictly to `10000` / `10002` system messages (skips other types and MIME/URL repairs).
        #[arg(long, conflicts_with_all = ["only_forwards", "only_malformed"])]
        only_system: bool,
        /// Restrict reparsing strictly to rows whose text still contains raw XML/HTML tags or placeholders.
        #[arg(long, conflicts_with_all = ["only_forwards", "only_system"])]
        only_malformed: bool,
    },
    /// Print archive health and counts as JSON.
    Status,
    /// Optional multi-currency billing report (requires `--features ledger`).
    #[cfg(feature = "ledger")]
    Ledger,
    /// Export confirmed settlements as CSV or Beancount (requires `--features ledger`).
    #[cfg(feature = "ledger")]
    LedgerExport {
        #[arg(value_enum)]
        format: LedgerFormat,
    },
}

#[derive(Subcommand)]
enum WechatCmd {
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
    },
    /// Read-only diagnostic inspecting an unencrypted iOS Finder backup for WeChat data.
    IosDoctor {
        /// Path to the iOS UDID backup folder containing `Manifest.db`.
        #[arg(long)]
        backup_dir: PathBuf,
        #[arg(long)]
        wxid: String,
        /// Optional directory containing WCDB Zstd dictionaries (`*.bin` or encrypted `*.zstd`).
        #[arg(long)]
        dict_dir: Option<PathBuf>,
    },
    /// Standalone local import from an unencrypted iOS Finder backup into `--root`.
    IosCollect {
        /// Path to the iOS UDID backup folder containing `Manifest.db`.
        #[arg(long)]
        backup_dir: PathBuf,
        #[arg(long)]
        wxid: String,
        #[arg(long)]
        state: PathBuf,
        /// Optional directory containing WCDB Zstd dictionaries (`*.bin` or encrypted `*.zstd`).
        #[arg(long)]
        dict_dir: Option<PathBuf>,
        #[arg(long)]
        since: Option<i64>,
        /// Stop after importing this many chat tables (useful for 1% sample verification).
        #[arg(long)]
        limit_tables: Option<usize>,
        #[arg(long)]
        force: bool,
    },
    /// Streaming, resumable Mac -> Linux HTTPS/2 import from an unencrypted iOS Finder backup.
    IosSync {
        /// Path to the iOS UDID backup folder containing `Manifest.db`.
        #[arg(long)]
        backup_dir: PathBuf,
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
        /// Optional directory containing WCDB Zstd dictionaries (`*.bin` or encrypted `*.zstd`).
        #[arg(long)]
        dict_dir: Option<PathBuf>,
        #[arg(long)]
        since: Option<i64>,
        /// Flush staged blobs to remote server once batch size reaches this many MiB.
        #[arg(long, default_value_t = 512)]
        batch_mb: u64,
        /// Flush staged records to remote server once batch reaches this many records.
        #[arg(long, default_value_t = 20_000)]
        batch_records: usize,
        /// Pass `no_index=1` to `/api/sync/batch` (much faster for bulk imports; run `wx-db rebuild` afterward).
        #[arg(long)]
        no_index: bool,
        /// Ignore previous `ios-state.json` checkpoints and re-import all chat tables.
        #[arg(long)]
        force: bool,
    },
}

#[cfg(feature = "ledger")]
#[derive(clap::ValueEnum, Clone)]
enum LedgerFormat {
    Csv,
    Beancount,
}

fn print_json<T: Serialize>(v: &T) -> Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, v)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

fn read_ingest_records(input: Option<PathBuf>) -> Result<Vec<IngestRecord>> {
    let reader: Box<dyn BufRead> = match input {
        Some(p) if p.as_os_str() != "-" => Box::new(BufReader::new(
            File::open(&p).with_context(|| format!("failed to open {}", p.display()))?,
        )),
        _ => Box::new(BufReader::new(io::stdin().lock())),
    };
    let mut records = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: IngestRecord = serde_json::from_str(trimmed)
            .with_context(|| format!("invalid JSONL ingest record on line {}", idx + 1))?;
        records.push(rec);
    }
    Ok(records)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Init { account } => {
            let db = ArchiveDb::init(&cli.root, &account)?;
            search::ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
            print_json(db.meta())
        }
        Cmd::Ingest { input, no_index } => {
            let records = read_ingest_records(input)?;
            let mut db = ArchiveDb::open(&cli.root)?;
            let stats = db.ingest_batch(&records)?;
            let indexed = if no_index {
                0
            } else {
                search::sync_dirty(&db)?
            };
            print_json(&serde_json::json!({
                "stats": stats,
                "indexed_dirty": indexed,
            }))
        }
        Cmd::ImportCsv {
            input,
            source,
            period_start,
            period_end,
            note,
        } => {
            let mut db = ArchiveDb::open(&cli.root)?;
            let rep = db.import_csv(&input, &source, period_start, period_end, note)?;
            print_json(&rep)
        }
        Cmd::ImportHtml {
            input,
            mhtml,
            publisher,
            url,
            force,
        } => {
            let mut db = ArchiveDb::open(&cli.root)?;
            let rep = article_import::import_file(
                &mut db,
                &input,
                mhtml,
                publisher.as_deref(),
                url.as_deref(),
                force,
            )?;
            print_json(&rep)
        }
        Cmd::FetchArticles {
            limit,
            min_delay_ms,
            max_delay_ms,
        } => {
            let mut db = ArchiveDb::open(&cli.root)?;
            let policy = FetchPolicy {
                min_delay_ms,
                max_delay_ms,
                ..Default::default()
            };
            let rep = article_fetch::fetch_pending(&mut db, &policy, limit).await?;
            print_json(&rep)
        }
        Cmd::FetchEmoticons {
            limit,
            delay_ms,
            seed_from_messages,
        } => {
            let mut db = ArchiveDb::open(&cli.root)?;
            let seeded = if seed_from_messages {
                wechat::emoticons::seed_from_messages(&mut db)?
            } else {
                0
            };
            let policy = wechat::emoticons::EmoticonFetchPolicy {
                delay_ms,
                ..Default::default()
            };
            let rep = wechat::emoticons::fetch_pending(&mut db, &policy, limit).await?;
            print_json(&serde_json::json!({
                "seeded_from_messages": seeded,
                "fetch": rep,
            }))
        }
        Cmd::Wechat { sub } => match sub {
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
            WechatCmd::Collect {
                wechat_dir,
                account,
                wxid,
                state,
                since,
            } => {
                let raw_key = wechat::keychain::load_key(&account)?;
                let mut db = ArchiveDb::open(&cli.root)?;
                let rep = wechat::collect_standalone(
                    &wechat_dir,
                    &wxid,
                    &raw_key,
                    &state,
                    &mut db,
                    since,
                )?;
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
            } => {
                let raw_key = wechat::keychain::load_key(&account)?;
                let source_batch = spool
                    .as_deref()
                    .and_then(wechat::realtime::RealtimeCollector::load_source_batch_readonly);
                let mut collector = wechat::realtime::RealtimeCollector::open(
                    wechat::realtime::RealtimeOptions {
                        wechat_dir,
                        wxid,
                        source_batch,
                        replay_since_ts: None,
                    },
                    raw_key,
                )?;
                let interval = std::time::Duration::from_millis(poll_ms.max(50));
                let stdout = io::stdout();

                #[cfg(unix)]
                let mut sigterm = tokio::signal::unix::signal(
                    tokio::signal::unix::SignalKind::terminate(),
                )?;

                let server = server
                    .or_else(|| std::env::var("WX_DB_SERVER_URL").ok())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());

                if let Some(server_url) = server {
                    let spool_dir = spool.unwrap_or_else(|| std::env::temp_dir().join("wx-db-spool"));
                    let mut cfg = wechat::spool::MemorySpoolConfig::new(spool_dir);
                    cfg.max_mem_bytes = max_mem_mb.max(4) * 1024 * 1024;
                    cfg.spill_after_ms = (spill_after_secs.max(5) as i64) * 1000;
                    cfg.flush_interval_ms = (flush_secs.max(1) as i64) * 1000;
                    let mut mem_spool = wechat::spool::MemorySpool::new(cfg);
                    let resolved_token =
                        wechat::keychain::resolve_sync_token(sync_token.as_deref());
                    let mut transport =
                        wechat::spool::HttpSyncTransport::new(&server_url, &resolved_token)?;

                    let emit_status = |kind: &str,
                                       spool: &wechat::spool::MemorySpool,
                                       col: &wechat::realtime::RealtimeCollector,
                                       flush: Option<&wechat::spool::FlushOutcome>|
                     -> Result<()> {
                        let line = serde_json::json!({
                            "type": kind,
                            "ts_ms": wx_db::db::now_ms(),
                            "message_shards": col.message_shard_count(),
                            "media_shards": col.media_shard_count(),
                            "pending_media": col.pending_media_count(),
                            "pending_voices": col.pending_voice_count(),
                            "spool": spool.stats(),
                            "flush": flush,
                        });
                        let mut out = stdout.lock();
                        serde_json::to_writer(&mut out, &line)?;
                        writeln!(out)?;
                        out.flush()?;
                        Ok(())
                    };

                    emit_status("ready", &mem_spool, &collector, None)?;
                    let mut last_heartbeat_ms = wx_db::db::now_ms();
                    let mut captured = 0usize;
                    let mut inflight: Option<(
                        std::sync::Arc<wechat::spool::PendingDelivery>,
                        tokio::task::JoinHandle<wechat::spool::DeliveryResult>,
                    )> = None;

                    loop {
                        let now = wx_db::db::now_ms();
                        let mut flushed_this_tick = false;
                        if inflight.as_ref().is_some_and(|(_, h)| h.is_finished()) {
                            if let Some((arc_delivery, handle)) = inflight.take() {
                                match handle.await {
                                    Ok(res) => {
                                        let delivery = std::sync::Arc::try_unwrap(arc_delivery)
                                            .unwrap_or_else(|a| (*a).clone());
                                        let outcome =
                                            mem_spool.complete_delivery(delivery, res, now)?;
                                        emit_status(
                                            "flush",
                                            &mem_spool,
                                            &collector,
                                            Some(&outcome),
                                        )?;
                                        last_heartbeat_ms = now;
                                        flushed_this_tick = true;
                                    }
                                    Err(err) => {
                                        eprintln!(
                                            "wx-db watch delivery worker panicked (requeuing): {err}"
                                        );
                                        mem_spool.requeue_delivery_ref(&arc_delivery, now);
                                    }
                                }
                            }
                        }

                        let events = match collector.poll_once() {
                            Ok(ev) => ev,
                            Err(err) => {
                                // Never crash out of `watch` on transient concurrent WeChat WAL/DB
                                // checkpoint errors — keep RAM spool intact and retry next tick.
                                eprintln!("wx-db watch poll warning (retrying): {err:#}");
                                Vec::new()
                            }
                        };
                        let now = wx_db::db::now_ms();
                        let mut spilled_in_push = false;
                        let captured_this_tick = events.len();
                        for ev in events {
                            if mem_spool.push_event(ev, now)? {
                                spilled_in_push = true;
                            }
                            captured += 1;
                        }

                        if inflight.is_none() {
                            if let Some(delivery) = mem_spool.take_delivery(now, false) {
                                let arc_delivery = std::sync::Arc::new(delivery);
                                let worker_delivery = std::sync::Arc::clone(&arc_delivery);
                                let mut tx = transport.clone();
                                let handle = tokio::task::spawn_blocking(move || {
                                    wechat::spool::execute_delivery(&mut tx, &worker_delivery)
                                });
                                inflight = Some((arc_delivery, handle));
                            }
                        }

                        if !flushed_this_tick {
                            if spilled_in_push || captured_this_tick > 0 {
                                emit_status("capture", &mem_spool, &collector, None)?;
                                last_heartbeat_ms = now;
                            } else if now - last_heartbeat_ms >= 15_000 {
                                emit_status("heartbeat", &mem_spool, &collector, None)?;
                                last_heartbeat_ms = now;
                            }
                        }

                        let hit_max = max_events.is_some_and(|lim| captured >= lim);
                        let stop_by_signal = if hit_max {
                            false
                        } else {
                            #[cfg(unix)]
                            {
                                tokio::select! {
                                    _ = tokio::signal::ctrl_c() => true,
                                    _ = sigterm.recv() => true,
                                    _ = tokio::time::sleep(interval) => false,
                                }
                            }
                            #[cfg(not(unix))]
                            {
                                tokio::select! {
                                    _ = tokio::signal::ctrl_c() => true,
                                    _ = tokio::time::sleep(interval) => false,
                                }
                            }
                        };

                        if hit_max || stop_by_signal {
                            if let Some((arc_delivery, handle)) = inflight.take() {
                                let shutdown_now = wx_db::db::now_ms();
                                match tokio::time::timeout(
                                    std::time::Duration::from_millis(1500),
                                    handle,
                                )
                                .await
                                {
                                    Ok(Ok(res)) => {
                                        let delivery = std::sync::Arc::try_unwrap(arc_delivery)
                                            .unwrap_or_else(|a| (*a).clone());
                                        let _ = mem_spool.complete_delivery(
                                            delivery,
                                            res,
                                            shutdown_now,
                                        );
                                    }
                                    _ => {
                                        // In-flight SSH/rsync did not finish within shutdown grace:
                                        // requeue it so `spill_to_disk` persists it idempotently.
                                        mem_spool.requeue_delivery_ref(&arc_delivery, shutdown_now);
                                    }
                                }
                            }
                            let outcome = if stop_by_signal {
                                // Fast disk spill on SIGTERM/Ctrl-C so short OS/GUI grace windows
                                // never SIGKILL before RAM recalls and media are persisted.
                                mem_spool.shutdown_spill_only(wx_db::db::now_ms())?
                            } else {
                                mem_spool.shutdown(&mut transport, wx_db::db::now_ms())?
                            };
                            let _ = emit_status("shutdown", &mem_spool, &collector, Some(&outcome));
                            break;
                        }
                    }
                    return Ok(());
                }

                eprintln!(
                    "wx-db watch ready: {} message shard(s), {} media shard(s), poll={}ms",
                    collector.message_shard_count(),
                    collector.media_shard_count(),
                    poll_ms.max(50),
                );
                let mut emitted = 0usize;
                loop {
                    let events = match collector.poll_once() {
                        Ok(ev) => ev,
                        Err(err) => {
                            eprintln!("wx-db watch poll warning (retrying): {err:#}");
                            Vec::new()
                        }
                    };
                    if !events.is_empty() {
                        let mut out = stdout.lock();
                        for ev in events {
                            serde_json::to_writer(&mut out, &ev)?;
                            writeln!(out)?;
                            emitted += 1;
                            if max_events.is_some_and(|lim| emitted >= lim) {
                                out.flush()?;
                                return Ok(());
                            }
                        }
                        out.flush()?;
                    }
                    #[cfg(unix)]
                    let stop = tokio::select! {
                        _ = tokio::signal::ctrl_c() => true,
                        _ = sigterm.recv() => true,
                        _ = tokio::time::sleep(interval) => false,
                    };
                    #[cfg(not(unix))]
                    let stop = tokio::select! {
                        _ = tokio::signal::ctrl_c() => true,
                        _ = tokio::time::sleep(interval) => false,
                    };
                    if stop {
                        eprintln!("wx-db watch stopped after {emitted} event(s)");
                        break;
                    }
                }
                Ok(())
            }
            WechatCmd::IosDoctor {
                backup_dir,
                wxid,
                dict_dir,
            } => {
                let rep = wechat::ios::ios_doctor(&backup_dir, &wxid, dict_dir.as_deref())?;
                print_json(&rep)
            }
            WechatCmd::IosCollect {
                backup_dir,
                wxid,
                state,
                dict_dir,
                since,
                limit_tables,
                force,
            } => {
                let mut db = ArchiveDb::open(&cli.root)?;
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
        },
        Cmd::Enrich {
            kind,
            cmd,
            endpoint,
            model,
            since,
            room,
            limit,
            force,
            retry_errors,
            retry_stale_empty,
            min_bytes,
            concurrency,
            no_index,
        } => {
            let opts = EnrichOptions {
                kind,
                cmd,
                endpoint,
                model,
                since,
                room,
                limit,
                force,
                retry_errors,
                retry_stale_empty,
                min_bytes,
                concurrency,
                no_index,
            };
            let rep = enrich::run_enrich_lock_free(&cli.root, &opts).await?;
            print_json(&rep)
        }
        Cmd::Web {
            bind,
            token,
            sync_token,
            no_auth,
        } => {
            let resolved_api = token
                .or_else(|| std::env::var("WX_DB_API_TOKEN").ok())
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            let resolved_sync = sync_token
                .or_else(|| std::env::var("WX_DB_SYNC_TOKEN").ok())
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty());
            if no_auth {
                if !bind.ip().is_loopback() {
                    eprintln!(
                        "WARNING: running wx-db web on non-loopback address {bind} with --no-auth"
                    );
                }
                web::serve(cli.root, bind, None, None).await
            } else {
                let Some(tok) = resolved_api else {
                    anyhow::bail!(
                        "API token authentication is enabled by default; set WX_DB_API_TOKEN or pass --token <TOKEN> (or pass --no-auth for local loopback debugging only)"
                    );
                };
                web::serve(cli.root, bind, Some(tok), resolved_sync).await
            }
        }
        Cmd::Search {
            text,
            room,
            sender,
            after,
            before,
            kind,
            has_image,
            same_image,
            exclude,
            limit,
            relevance,
        } => {
            let db = ArchiveDb::open_readonly(&cli.root)?;
            let q = MessageSearchQuery {
                text,
                room,
                sender,
                after,
                before,
                kind,
                has_image,
                same_image,
                exclude,
                limit,
                relevance,
                cursor: None,
                skip_facets: false,
            };
            let res = search::search_messages(&db, &q)?;
            print_json(&res)
        }
        Cmd::ArticleSearch {
            text,
            publisher,
            limit,
            relevance,
        } => {
            let db = ArchiveDb::open_readonly(&cli.root)?;
            let q = ArticleSearchQuery {
                text,
                publisher,
                limit,
                relevance,
                ..Default::default()
            };
            let res = search::search_articles(&db, &q)?;
            print_json(&res)
        }
        Cmd::Context {
            message_id,
            before,
            after,
        } => {
            let db = ArchiveDb::open_readonly(&cli.root)?;
            let rows = db.message_context(message_id, before, after)?;
            print_json(&rows)
        }
        Cmd::Contacts { query, room, limit } => {
            let db = ArchiveDb::open_readonly(&cli.root)?;
            let idx = ContactIndex::load(db.conn())?;
            let hits = idx.search(&query, room.as_deref(), limit);
            print_json(&hits)
        }
        Cmd::Annotate {
            kind,
            id,
            note,
            clear_note,
            tag,
        } => {
            let mut db = ArchiveDb::open(&cli.root)?;
            let note_arg = if clear_note {
                Some(None)
            } else {
                note.as_deref().map(Some)
            };
            let tags_arg = if tag.is_empty() {
                None
            } else {
                Some(tag.as_slice())
            };
            db.set_annotation(&kind, id, note_arg, tags_arg)?;
            let indexed = search::sync_dirty(&db)?;
            print_json(&serde_json::json!({ "ok": true, "indexed_dirty": indexed }))
        }
        Cmd::Snapshot {
            dest,
            corrupt_exclude,
        } => {
            if dest == std::path::Path::new("-") {
                let mut stdout = io::stdout().lock();
                let rep = ArchiveDb::snapshot_to_writer(
                    &cli.root,
                    &mut stdout,
                    corrupt_exclude.as_deref(),
                )?;
                writeln!(io::stderr(), "{}", serde_json::to_string(&rep)?)?;
                Ok(())
            } else {
                let db = ArchiveDb::open(&cli.root)?;
                let rep = db.snapshot(&dest, corrupt_exclude.as_deref())?;
                print_json(&rep)
            }
        }
        Cmd::Verify => {
            let rep = objects::verify_all_lock_free(&cli.root)?;
            print_json(&rep)?;
            if !rep.missing.is_empty() || !rep.corrupt.is_empty() {
                anyhow::bail!(
                    "integrity check failed: {} missing, {} corrupt",
                    rep.missing.len(),
                    rep.corrupt.len()
                );
            }
            Ok(())
        }
        Cmd::Repair { replacement } => {
            let db = ArchiveDb::open(&cli.root)?;
            let rep = objects::repair_blob(&db, &replacement)?;
            print_json(&rep)
        }
        Cmd::PurgeBlob {
            sha256,
            reason,
            block_rescan,
        } => {
            let mut db = ArchiveDb::open(&cli.root)?;
            let rep = db.purge_blob(&sha256, &reason, block_rescan)?;
            print_json(&rep)
        }
        Cmd::PurgeRecord {
            kind,
            id,
            block_rescan,
            vacuum,
        } => {
            let mut db = ArchiveDb::open(&cli.root)?;
            let rep = db.purge_record(&kind, id, block_rescan, vacuum)?;
            let indexed = search::sync_dirty(&db)?;
            print_json(&serde_json::json!({ "purge": rep, "indexed_dirty": indexed }))
        }
        Cmd::Rebuild => {
            let db = ArchiveDb::open(&cli.root)?;
            let rep = search::rebuild(&db)?;
            print_json(&rep)
        }
        Cmd::ReparseMessages {
            only_forwards,
            only_system,
            only_malformed,
        } => {
            let mut db = ArchiveDb::open(&cli.root)?;
            let scope = if only_forwards {
                wx_db::db::ReparseScope::OnlyForwards
            } else if only_system {
                wx_db::db::ReparseScope::OnlySystem
            } else if only_malformed {
                wx_db::db::ReparseScope::OnlyMalformed
            } else {
                wx_db::db::ReparseScope::All
            };
            let updated = db.reparse_existing_messages_scoped(scope)?;
            let skip_extra = only_forwards || only_system || only_malformed;
            let video_repaired = if skip_extra {
                0
            } else {
                db.repair_video_attachment_mimes()?
            };
            let urls_repaired = if skip_extra {
                0
            } else {
                db.repair_article_urls()?
            };
            let indexed = search::sync_dirty(&db)?;
            print_json(&serde_json::json!({
                "only_forwards": only_forwards,
                "only_system": only_system,
                "only_malformed": only_malformed,
                "messages_reparsed": updated,
                "video_mimes_repaired": video_repaired,
                "article_urls_repaired": urls_repaired,
                "indexed_dirty": indexed,
            }))
        }
        Cmd::Status => {
            let db = ArchiveDb::open_readonly(&cli.root)?;
            let st = db.status_summary()?;
            print_json(&st)
        }
        #[cfg(feature = "ledger")]
        Cmd::Ledger => {
            let db = ArchiveDb::open_readonly(&cli.root)?;
            print_json(&db.ledger_report()?)
        }
        #[cfg(feature = "ledger")]
        Cmd::LedgerExport { format } => {
            let db = ArchiveDb::open_readonly(&cli.root)?;
            let report = db.ledger_report()?;
            let mut out = BufWriter::new(io::stdout().lock());
            match format {
                LedgerFormat::Csv => wx_db::ledger::export::write_csv(&report, &mut out)?,
                LedgerFormat::Beancount => {
                    wx_db::ledger::export::write_beancount(&report, &mut out)?
                }
            }
            out.flush()?;
            Ok(())
        }
    }
}
