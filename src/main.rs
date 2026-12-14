#![forbid(unsafe_code)]

use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Write},
    path::PathBuf,
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;

use wx_db::{
    contacts::ContactIndex,
    db::{ArchiveDb, IngestRecord},
    objects,
    search::{self, ArticleSearchQuery, MessageSearchQuery},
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Init { account } => {
            let db = ArchiveDb::init(&cli.root, &account)?;
            search::ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
            print_json(db.meta())
        }
        Cmd::Ingest { input } => {
            let records = read_ingest_records(input)?;
            let mut db = ArchiveDb::open(&cli.root)?;
            let stats = db.ingest_batch(&records)?;
            let indexed = search::sync_dirty(&db)?;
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
            let db = ArchiveDb::open(&cli.root)?;
            let rep = db.snapshot(&dest, corrupt_exclude.as_deref())?;
            print_json(&rep)
        }
        Cmd::Verify => {
            let db = ArchiveDb::open(&cli.root)?;
            let rep = objects::verify_all(&db)?;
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
