//! Server & archive maintenance CLI commands (`wx-db-server`).
use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::{
    articles::{
        fetch::{self as article_fetch, FetchPolicy},
        import as article_import,
    },
    contacts::ContactIndex,
    db::{ArchiveDb, IngestRecord, IngestStats, ReparseScope, DEFAULT_OCR_MIN_BYTES},
    emoticons,
    enrich::{self, EnrichOptions},
    objects,
    search::{self, ArticleSearchQuery, MessageSearchQuery},
    web,
};

#[derive(Parser)]
#[command(
    name = "wx-db",
    about = "Local-first single-owner personal WeChat archive server"
)]
struct ServerCli {
    /// Archive root directory containing `archive.db` and `objects/`.
    #[arg(long, global = true, default_value = ".")]
    root: PathBuf,
    #[command(subcommand)]
    cmd: ServerCmd,
}

#[derive(Subcommand)]
pub enum ServerCmd {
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
    /// Losslessly compact existing archived article HTML (zstd-15) and PNG/GIF images (lossless WebP).
    CompactArticleBlobs {
        /// Only compact archived article HTML blobs.
        #[arg(long)]
        html_only: bool,
        /// Only compact PNG/GIF article image blobs.
        #[arg(long)]
        images_only: bool,
        /// Maximum number of blobs to compact (0 = all).
        #[arg(long, default_value_t = 0)]
        limit: usize,
        /// Report potential savings without modifying `objects/` or `archive.db`.
        #[arg(long)]
        dry_run: bool,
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
        /// Minimum blob size in bytes (defaults to 10240 for `ocr`, 0 for `transcript`).
        #[arg(long)]
        min_bytes: Option<u64>,
        /// Number of concurrent decode + inference requests (1..=32).
        #[arg(short = 'j', long, default_value_t = 4)]
        concurrency: usize,
        /// Write enrichments to SQLite only without updating Tantivy (run `wx-db rebuild` after bulk backfill).
        #[arg(long)]
        no_index: bool,
    },
    /// Incrementally build or rebuild the append-only semantic vector index (`views/vector/`).
    Embed {
        /// OpenAI-compatible embeddings endpoint URL (or set `WX_DB_EMBED_ENDPOINT`).
        #[arg(long)]
        endpoint: Option<String>,
        /// Optional Bearer token for the embeddings endpoint (or set `WX_DB_EMBED_API_KEY`).
        #[arg(long)]
        api_key: Option<String>,
        /// Embedding model identifier recorded in `views/vector/manifest.json`.
        #[arg(long)]
        model: Option<String>,
        /// Target MRL vector dimension (multiple of 64, default 512).
        #[arg(long)]
        dims: Option<usize>,
        /// Domain scope: `all`, `messages`, `articles`, or `moments`.
        #[arg(long, default_value = "all")]
        scope: String,
        /// Maximum chunks to embed in this run (`0` = unlimited until caught up).
        #[arg(long, default_value_t = 0)]
        limit: usize,
        /// Texts sent per `/v1/embeddings` HTTP call.
        #[arg(long, default_value_t = 32)]
        batch_size: usize,
        /// Reset `views/vector/` and rebuild from scratch (required when changing model/dims).
        #[arg(long)]
        rebuild: bool,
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
        /// Use strict literal `exact` matching instead of query-time relaxed `smart` matching.
        #[arg(long)]
        exact: bool,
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
        /// Use strict literal `exact` matching instead of query-time relaxed `smart` matching.
        #[arg(long)]
        exact: bool,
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
    /// Merge eligible existing message index segments without reindexing messages.
    CompactIndex,
    /// Rebuild `views/tantivy` offline and atomically swap the active symlink.
    Rebuild,
    /// Re-parse existing archived rich XML messages (stickers, video channels, mini-programs, etc.) into readable text.
    ReparseMessages {
        #[arg(long, conflicts_with_all = ["only_system", "only_malformed", "only_article_urls"])]
        only_forwards: bool,
        #[arg(long, conflicts_with_all = ["only_forwards", "only_malformed", "only_article_urls"])]
        only_system: bool,
        #[arg(long, conflicts_with_all = ["only_forwards", "only_system", "only_article_urls"])]
        only_malformed: bool,
        #[arg(long, conflicts_with_all = ["only_forwards", "only_system", "only_malformed"])]
        only_article_urls: bool,
    },
    /// Upgrade existing `thumb` (and smaller mid-res `original`) image attachments by reusing the
    /// largest already-archived `original` blob sharing the exact same `thumb_sha256`.
    RepairImageOriginals,
    /// Remove unreferenced non-purged blobs (e.g., superseded mid-res images or rotated avatars)
    /// and their cached derivatives after an age grace window.
    PruneOrphanBlobs {
        /// Minimum blob age in seconds before pruning (default 86400 = 24 hours).
        #[arg(long, default_value_t = 86_400)]
        min_age_secs: u64,
        /// Maximum orphan blobs to prune in one pass (`0` = all).
        #[arg(long, default_value_t = 0)]
        limit: usize,
        /// Report eligible orphan blobs and reclaimable bytes without deleting anything.
        #[arg(long)]
        dry_run: bool,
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

#[cfg(feature = "ledger")]
#[derive(clap::ValueEnum, Clone)]
pub enum LedgerFormat {
    Csv,
    Beancount,
}

pub fn print_json<T: Serialize>(v: &T) -> Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, v)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

const INGEST_CHUNK_SIZE: usize = 5_000;

fn accumulate_ingest_stats(total: &mut IngestStats, delta: IngestStats) {
    let IngestStats {
        blobs_installed,
        contacts_upserted,
        messages_upserted,
        recalls_applied,
        articles_upserted,
        statements_upserted,
        moments_upserted,
        transfers_upserted,
        room_members_upserted,
        sessions_upserted,
        friend_requests_upserted,
        moment_notifications_upserted,
        solitaires_upserted,
        emoticon_packages_upserted,
        emoticons_upserted,
        skipped_blocklisted,
    } = delta;
    total.blobs_installed += blobs_installed;
    total.contacts_upserted += contacts_upserted;
    total.messages_upserted += messages_upserted;
    total.recalls_applied += recalls_applied;
    total.articles_upserted += articles_upserted;
    total.statements_upserted += statements_upserted;
    total.moments_upserted += moments_upserted;
    total.transfers_upserted += transfers_upserted;
    total.room_members_upserted += room_members_upserted;
    total.sessions_upserted += sessions_upserted;
    total.friend_requests_upserted += friend_requests_upserted;
    total.moment_notifications_upserted += moment_notifications_upserted;
    total.solitaires_upserted += solitaires_upserted;
    total.emoticon_packages_upserted += emoticon_packages_upserted;
    total.emoticons_upserted += emoticons_upserted;
    total.skipped_blocklisted += skipped_blocklisted;
}

fn ingest_jsonl_stream(db: &mut ArchiveDb, file: Option<File>) -> Result<IngestStats> {
    let mut reader: Box<dyn BufRead> = match file {
        Some(f) => Box::new(BufReader::new(f)),
        None => Box::new(BufReader::new(io::stdin().lock())),
    };
    let mut total = IngestStats::default();
    let mut chunk: Vec<IngestRecord> = Vec::with_capacity(INGEST_CHUNK_SIZE);
    let mut line = String::new();
    let mut line_no = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        line_no += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: IngestRecord = serde_json::from_str(trimmed)
            .with_context(|| format!("invalid JSONL ingest record on line {line_no}"))?;
        chunk.push(rec);
        if chunk.len() >= INGEST_CHUNK_SIZE {
            let stats = db.ingest_batch(&chunk)?;
            accumulate_ingest_stats(&mut total, stats);
            chunk.clear();
        }
    }
    if !chunk.is_empty() {
        let stats = db.ingest_batch(&chunk)?;
        accumulate_ingest_stats(&mut total, stats);
    }
    Ok(total)
}

pub async fn run() -> Result<()> {
    let cli = ServerCli::parse();
    dispatch(&cli.root, cli.cmd).await
}

pub async fn dispatch(root: &Path, cmd: ServerCmd) -> Result<()> {
    match cmd {
        ServerCmd::Init { account } => {
            let db = ArchiveDb::init(root, &account)?;
            search::ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
            print_json(db.meta())
        }
        ServerCmd::Ingest { input, no_index } => {
            let file = match input {
                Some(p) if p.as_os_str() != "-" => Some(
                    File::open(&p).with_context(|| format!("failed to open {}", p.display()))?,
                ),
                _ => None,
            };
            let mut db = ArchiveDb::open(root)?;
            let stats = ingest_jsonl_stream(&mut db, file)?;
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
        ServerCmd::ImportCsv {
            input,
            source,
            period_start,
            period_end,
            note,
        } => {
            let mut db = ArchiveDb::open(root)?;
            let rep = db.import_csv(&input, &source, period_start, period_end, note)?;
            print_json(&rep)
        }
        ServerCmd::ImportHtml {
            input,
            mhtml,
            publisher,
            url,
            force,
        } => {
            let mut db = ArchiveDb::open(root)?;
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
        ServerCmd::FetchArticles {
            limit,
            min_delay_ms,
            max_delay_ms,
        } => {
            let policy = FetchPolicy {
                min_delay_ms,
                max_delay_ms,
                ..Default::default()
            };
            let rep = article_fetch::fetch_pending_lock_free(root, &policy, limit).await?;
            print_json(&rep)
        }
        ServerCmd::CompactArticleBlobs {
            html_only,
            images_only,
            limit,
            dry_run,
        } => {
            let opts = crate::articles::compact::CompactOptions {
                compact_html: !images_only || html_only,
                compact_images: !html_only || images_only,
                limit,
                dry_run,
            };
            let rep = crate::articles::compact::compact_article_blobs_lock_free(root, opts).await?;
            print_json(&rep)
        }
        ServerCmd::FetchEmoticons {
            limit,
            delay_ms,
            seed_from_messages,
        } => {
            let seeded = if seed_from_messages {
                let mut db = ArchiveDb::open(root)?;
                emoticons::seed_from_messages(&mut db)?
            } else {
                0
            };
            let policy = emoticons::EmoticonFetchPolicy {
                delay_ms,
                ..Default::default()
            };
            let rep = emoticons::fetch_pending_lock_free(root, &policy, limit).await?;
            print_json(&serde_json::json!({
                "seeded_from_messages": seeded,
                "fetch": rep,
            }))
        }
        ServerCmd::Enrich {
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
            let min_bytes = min_bytes.unwrap_or_else(|| {
                if kind == "ocr" {
                    DEFAULT_OCR_MIN_BYTES as u64
                } else {
                    0
                }
            });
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
            let rep = enrich::run_enrich_lock_free(root, &opts).await?;
            print_json(&rep)
        }
        ServerCmd::Embed {
            endpoint,
            api_key,
            model,
            dims,
            scope,
            limit,
            batch_size,
            rebuild,
        } => {
            let env_cfg = crate::embed::EmbedConfig::from_env();
            let resolved_ep = endpoint
                .map(|e| crate::embed::EmbedConfig::normalize_endpoint(&e))
                .or_else(|| env_cfg.as_ref().map(|c| c.endpoint.clone()))
                .ok_or_else(|| {
                    anyhow::anyhow!("set WX_DB_EMBED_ENDPOINT or pass --endpoint <URL>")
                })?;
            let resolved_model = model
                .or_else(|| env_cfg.as_ref().map(|c| c.model.clone()))
                .unwrap_or_else(|| crate::vector::DEFAULT_EMBED_MODEL.to_string());
            let resolved_dims = dims
                .or_else(|| env_cfg.as_ref().map(|c| c.dims))
                .unwrap_or(crate::vector::DEFAULT_EMBED_DIMS);
            let resolved_key = api_key.or_else(|| env_cfg.as_ref().and_then(|c| c.api_key.clone()));
            let query_prefix = env_cfg
                .as_ref()
                .and_then(|c| c.query_prefix.clone())
                .or_else(|| crate::embed::EmbedConfig::default_query_prefix(&resolved_model));
            let mut opts = crate::embed::EmbedRunOptions::new(crate::embed::EmbedConfig {
                endpoint: resolved_ep,
                api_key: resolved_key,
                model: resolved_model,
                dims: resolved_dims,
                query_prefix,
            });
            opts.scope = crate::vector::chunker::EmbedScope::parse(Some(&scope));
            opts.limit = limit;
            opts.batch_size = batch_size;
            opts.rebuild = rebuild;
            let rep = crate::embed::run_embed_incremental(root, &opts).await?;
            print_json(&rep)
        }
        ServerCmd::Web {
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
                web::serve(root.to_path_buf(), bind, None, None).await
            } else {
                let Some(tok) = resolved_api else {
                    anyhow::bail!(
                        "API token authentication is enabled by default; set WX_DB_API_TOKEN or pass --token <TOKEN> (or pass --no-auth for local loopback debugging only)"
                    );
                };
                web::serve(root.to_path_buf(), bind, Some(tok), resolved_sync).await
            }
        }
        ServerCmd::Search {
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
            exact,
        } => {
            let db = ArchiveDb::open_readonly(root)?;
            let mode = if exact || same_image {
                search::SearchMode::Exact
            } else {
                search::SearchMode::Smart
            };
            let q = MessageSearchQuery {
                text,
                room,
                sender,
                after,
                before,
                kind,
                tag: None,
                has_image,
                same_image,
                exclude,
                limit,
                relevance,
                cursor: None,
                skip_facets: false,
                mode,
                tz_offset_mins: 0,
            };
            let res = search::search_messages(&db, &q)?;
            print_json(&res)
        }
        ServerCmd::ArticleSearch {
            text,
            publisher,
            limit,
            relevance,
            exact,
        } => {
            let db = ArchiveDb::open_readonly(root)?;
            let mode = if exact {
                search::SearchMode::Exact
            } else {
                search::SearchMode::Smart
            };
            let q = ArticleSearchQuery {
                text,
                publisher,
                limit,
                relevance,
                mode,
                ..Default::default()
            };
            let res = search::search_articles(&db, &q)?;
            print_json(&res)
        }
        ServerCmd::Context {
            message_id,
            before,
            after,
        } => {
            let db = ArchiveDb::open_readonly(root)?;
            let rows = db.message_context(message_id, before, after)?;
            print_json(&rows)
        }
        ServerCmd::Contacts { query, room, limit } => {
            let db = ArchiveDb::open_readonly(root)?;
            let idx = ContactIndex::load(db.conn())?;
            let hits = idx.search(&query, room.as_deref(), limit);
            print_json(&hits)
        }
        ServerCmd::Annotate {
            kind,
            id,
            note,
            clear_note,
            tag,
        } => {
            let mut db = ArchiveDb::open(root)?;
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
        ServerCmd::Snapshot {
            dest,
            corrupt_exclude,
        } => {
            if dest == Path::new("-") {
                let mut stdout = io::stdout().lock();
                let rep =
                    ArchiveDb::snapshot_to_writer(root, &mut stdout, corrupt_exclude.as_deref())?;
                writeln!(io::stderr(), "{}", serde_json::to_string(&rep)?)?;
                Ok(())
            } else {
                let db = ArchiveDb::open(root)?;
                let rep = db.snapshot(&dest, corrupt_exclude.as_deref())?;
                print_json(&rep)
            }
        }
        ServerCmd::Verify => {
            let rep = objects::verify_all_lock_free(root)?;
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
        ServerCmd::Repair { replacement } => {
            let db = ArchiveDb::open(root)?;
            let rep = objects::repair_blob(&db, &replacement)?;
            print_json(&rep)
        }
        ServerCmd::PurgeBlob {
            sha256,
            reason,
            block_rescan,
        } => {
            let mut db = ArchiveDb::open(root)?;
            let rep = db.purge_blob(&sha256, &reason, block_rescan)?;
            print_json(&rep)
        }
        ServerCmd::PurgeRecord {
            kind,
            id,
            block_rescan,
            vacuum,
        } => {
            let mut db = ArchiveDb::open(root)?;
            let rep = db.purge_record(&kind, id, block_rescan, vacuum)?;
            let indexed = search::sync_dirty(&db)?;
            print_json(&serde_json::json!({ "purge": rep, "indexed_dirty": indexed }))
        }
        ServerCmd::CompactIndex => {
            let db = ArchiveDb::open(root)?;
            let merged_segments = search::compact_message_index(&db)?;
            print_json(&serde_json::json!({ "merged_segments": merged_segments }))
        }
        ServerCmd::Rebuild => {
            let rep = search::rebuild_lock_free(root)?;
            print_json(&rep)
        }
        ServerCmd::ReparseMessages {
            only_forwards,
            only_system,
            only_malformed,
            only_article_urls,
        } => {
            let mut db = ArchiveDb::open(root)?;
            if only_article_urls {
                let urls_repaired = db.repair_article_urls()?;
                return print_json(&serde_json::json!({
                    "only_article_urls": true,
                    "article_urls_repaired": urls_repaired,
                }));
            }
            let scope = if only_forwards {
                ReparseScope::OnlyForwards
            } else if only_system {
                ReparseScope::OnlySystem
            } else if only_malformed {
                ReparseScope::OnlyMalformed
            } else {
                ReparseScope::All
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
                "only_article_urls": false,
                "messages_reparsed": updated,
                "video_mimes_repaired": video_repaired,
                "article_urls_repaired": urls_repaired,
                "indexed_dirty": indexed,
            }))
        }
        ServerCmd::RepairImageOriginals => {
            let mut db = ArchiveDb::open(root)?;
            let rep = db.repair_reusable_image_originals()?;
            let indexed = if rep.messages_dirtied > 0 {
                search::sync_dirty(&db)?
            } else {
                0
            };
            print_json(&serde_json::json!({
                "thumbs_upgraded": rep.thumbs_upgraded,
                "hd_upgraded": rep.hd_upgraded,
                "messages_dirtied": rep.messages_dirtied,
                "indexed_dirty": indexed,
            }))
        }
        ServerCmd::PruneOrphanBlobs {
            min_age_secs,
            limit,
            dry_run,
        } => {
            let mut db = ArchiveDb::open(root)?;
            let rep = db.prune_orphan_blobs(crate::db::PruneOrphanBlobsOptions {
                min_age_secs,
                limit,
                dry_run,
            })?;
            print_json(&rep)
        }
        ServerCmd::Status => {
            let db = ArchiveDb::open_readonly(root)?;
            let st = db.status_summary()?;
            print_json(&st)
        }
        #[cfg(feature = "ledger")]
        ServerCmd::Ledger => {
            let db = ArchiveDb::open_readonly(root)?;
            print_json(&db.ledger_report()?)
        }
        #[cfg(feature = "ledger")]
        ServerCmd::LedgerExport { format } => {
            let db = ArchiveDb::open_readonly(root)?;
            let report = db.ledger_report()?;
            let mut out = BufWriter::new(io::stdout().lock());
            match format {
                LedgerFormat::Csv => crate::ledger::export::write_csv(&report, &mut out)?,
                LedgerFormat::Beancount => {
                    crate::ledger::export::write_beancount(&report, &mut out)?
                }
            }
            out.flush()?;
            Ok(())
        }
    }
}
