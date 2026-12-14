use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};
use wx_db::{
    contacts::Options,
    search::{Filter, Search},
    Archive, Catalog, Fact,
};
mod web;

#[derive(Parser)]
#[command(
    version,
    about = "Owner-local archive. Input and output are explicit; no automatic account discovery."
)]
struct Cli {
    /// Explicit account directory; never inferred from a live application.
    #[arg(long, global = true, default_value = "wx-archive")]
    root: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}
#[derive(Subcommand)]
enum Cmd {
    /// Create an archive in a fresh directory.
    Init {
        #[arg(long)]
        account: String,
    },
    /// Commit owner-supplied JSONL, leaving the read model for the next sync or query.
    Import {
        input: PathBuf,
    },
    /// Producer-side journal. Here --root identifies the producer journal directory only.
    Producer {
        #[arg(long)]
        account: String,
        #[arg(long)]
        producer: String,
        #[command(subcommand)]
        operation: ProducerCommand,
    },
    /// Commit one producer batch from stdin and return a machine-readable durable receipt.
    Receive,
    /// Output original envelopes in archive sequence order.
    Export,
    /// Inspect one observation and its stable record anchor.
    Fact {
        uid: String,
    },
    /// Advance catalog and lexical reader from their own durable cuts.
    Sync,
    /// Build a new catalog generation, then regenerate lexical search.
    Rebuild,
    /// Check durable inputs and the pending read-model state.
    Status,
    /// Check source envelopes, object bytes, and missing references.
    Audit,
    /// Stream an original object into the local vault.
    Put {
        input: PathBuf,
    },
    /// Write one original object to standard output.
    Object {
        hash: String,
    },
    /// Backup to an empty local directory. The resulting bundle is NOT encrypted.
    Backup {
        destination: PathBuf,
    },
    /// Verify a local bundle in a temporary directory without changing an active archive.
    VerifyRestore {
        bundle: PathBuf,
    },
    /// Restore an independent bundle to an empty --root and rebuild both views.
    Restore {
        bundle: PathBuf,
    },
    Search(Filter),
    /// Additional distinct roots for one approved Han phrase, never a rewrite of exact hits.
    Suggest {
        #[arg(long)]
        pairs: PathBuf,
        #[command(flatten)]
        filter: Filter,
    },
    Context {
        handle: String,
        #[arg(long, default_value_t = 25)]
        radius: usize,
    },
    Timeline {
        room: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    Names {
        text: String,
        #[arg(long, default_value = "person")]
        kind: String,
        #[arg(long, default_value = "global")]
        scope: String,
        #[arg(long)]
        current: bool,
        #[arg(long)]
        suggest: bool,
    },
    Issues,
    /// Archive an original UTF-8 CSV as a statement fact. Ledger interpretation is a separate step.
    ImportCsv {
        input: PathBuf,
    },
    /// Compute the ledger from stored statement objects.
    Ledger,
    /// Loopback UI, optionally following an owner-controlled drop directory.
    Serve {
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// Process immutable JSONL files only; publish each by atomic rename.
        #[arg(long)]
        inbox: Option<PathBuf>,
    },
}
#[derive(Subcommand)]
enum ProducerCommand {
    /// Observe a local snapshot of source rows (JSONL).
    Observe { input: PathBuf },
    /// Read one delivery batch; no journal deletion occurs here.
    Batch,
    /// Inspect delivery backlog and coverage without acknowledging anything.
    Status,
    /// Re-offer retained items to a new receiver incarnation. The receiver deduplicates them.
    Reoffer {
        #[arg(long)]
        destination: String,
        #[arg(long)]
        incarnation: String,
    },
    /// Apply a trusted receipt received on stdin for the specified archive.
    Confirm {
        #[arg(long)]
        destination: String,
        #[arg(long)]
        incarnation: String,
    },
}
fn run_producer(root: &Path, account: &str, producer: &str, op: ProducerCommand) -> Result<()> {
    use wx_db::{delivery, journal::Journal};
    ensure!(
        !root.join("archive.db").exists(),
        "use a separate journal directory"
    );
    let mut journal = Journal::open(root, account, producer)?;
    match op {
        ProducerCommand::Observe { input } => output(
            json!({"captured":delivery::capture(&mut journal,BufReader::new(File::open(input)?))?}),
        ),
        ProducerCommand::Status => output(journal.diagnostics()?),
        ProducerCommand::Reoffer {
            destination,
            incarnation,
        } => output(journal.reconcile_destination(&destination, &incarnation, &[])?),
        ProducerCommand::Batch => {
            delivery::write_batch(&journal, BufWriter::new(io::stdout().lock()))
        }
        ProducerCommand::Confirm {
            destination,
            incarnation,
        } => {
            let receipt = serde_json::from_reader(io::stdin().lock().take(1024 * 1024))?;
            delivery::confirm(&mut journal, &destination, &incarnation, &receipt)?;
            output(json!({"acknowledged":receipt.accepted.len()}))
        }
    }
}
fn output(data: impl Serialize) -> Result<()> {
    let mut w = BufWriter::new(io::stdout().lock());
    serde_json::to_writer(&mut w, &data)?;
    w.write_all(b"\n")?;
    w.flush()?;
    Ok(())
}
fn publish(a: &Archive, c: &Catalog) -> Result<()> {
    let s = Search::open(a, c)?;
    output(
        json!({"archive":a.identity(),"head":a.head()?,"catalog":c.health()?,"epoch":c.epoch,"search_cut":s.seq()}),
    )
}
fn restore(bundle: &Path, root: &Path) -> Result<()> {
    let a = Archive::restore(bundle, root)?;
    let c = Catalog::open(&a)?;
    let inventory = a.audit()?;
    publish(&a, &c)?;
    ensure!(
        inventory.missing.is_empty(),
        "restored cut has missing objects"
    );
    Ok(())
}
fn main() -> Result<()> {
    let Cli { root, cmd } = Cli::parse();
    match cmd {
        Cmd::Producer {
            account,
            producer,
            operation,
        } => return run_producer(&root, &account, &producer, operation),
        Cmd::Init { account } => return output(Archive::init(&root, &account)?.identity()),
        Cmd::Restore { bundle } => return restore(&bundle, &root),
        Cmd::VerifyRestore { bundle } => {
            let temp = tempfile::tempdir()?;
            return restore(&bundle, &temp.path().join("restored"));
        }
        _ => {}
    }
    let mut a = Archive::open(&root)?;
    match cmd {
        Cmd::Import { input } => {
            let n = if input == Path::new("-") {
                a.import(io::stdin().lock())?
            } else {
                a.import(BufReader::new(File::open(input)?))?
            };
            output(json!({"inserted":n,"head":a.head()?}))
        }
        Cmd::Receive => output(wx_db::delivery::receive(&mut a, io::stdin().lock())?),
        Cmd::Export => a.export(BufWriter::new(io::stdout().lock())),
        Cmd::Fact { uid } => {
            let bytes = a.raw(&uid)?.context("observation not found")?;
            let f = Fact::parse(&bytes)?;
            output(json!({"anchor":f.anchor(),"fact":serde_json::from_slice::<Value>(&bytes)?}))
        }
        Cmd::Audit => {
            let inv = a.audit()?;
            output(&inv)?;
            ensure!(inv.missing.is_empty(), "missing referenced objects");
            Ok(())
        }
        Cmd::Put { input } => output(a.put_object(File::open(input)?)?),
        Cmd::Object { hash } => {
            io::copy(&mut a.object(&hash)?, &mut io::stdout().lock())?;
            Ok(())
        }
        Cmd::Backup { destination } => output(a.backup(&destination)?),
        Cmd::Rebuild => publish(&a, &Catalog::rebuild(&a)?),
        Cmd::Sync => publish(&a, &Catalog::open(&a)?),
        Cmd::Status => output(
            json!({"archive":a.identity(),"head":a.head()?,"catalog_after_catch_up":Catalog::open(&a)?.health()?}),
        ),
        Cmd::Search(f) => {
            let c = Catalog::open(&a)?;
            output(Search::open(&a, &c)?.run(&c, &f)?)
        }
        Cmd::Timeline { room, limit } => output(Catalog::open(&a)?.timeline(&room, limit)?),
        Cmd::Context { handle, radius } => output(Catalog::open(&a)?.context(&handle, radius)?),
        Cmd::Issues => output(Catalog::open(&a)?.issues()?),
        Cmd::Names {
            text,
            kind,
            scope,
            current,
            suggest,
        } => {
            let c = Catalog::open(&a)?;
            let names = c.name_index()?;
            let opts = Options {
                scope,
                kind,
                past: !current,
                ..Default::default()
            };
            let exact = names.search(&text, &opts)?;
            let alternatives = if suggest && exact.is_empty() {
                names.suggest(&text, &opts)?
            } else {
                vec![]
            };
            output(json!({"exact":exact,"suggestions":alternatives}))
        }
        Cmd::ImportCsv { input } => {
            let object = a.put_object(File::open(input)?)?;
            let f = Fact {
                uid: format!("csv:{}", object.hash),
                account: a.identity().account.clone(),
                producer: "local-csv".into(),
                generation: "statements".into(),
                stream: "statement".into(),
                record: object.hash.clone(),
                version: 1,
                observed: 0,
                payload: json!({"hash":object.hash}),
            };
            output(a.append(&[serde_json::to_vec(&f)?])?)
        }
        Cmd::Ledger => output(a.ledger()?),
        Cmd::Suggest { pairs, filter } => {
            let reviewed: Vec<(String, String)> =
                serde_json::from_reader(BufReader::new(File::open(pairs)?))?;
            let c = Catalog::open(&a)?;
            let s = Search::open(&a, &c)?;
            output(wx_db::suggestions::alternatives(
                &s, &c, &filter, &reviewed,
            )?)
        }
        Cmd::Serve { port, inbox } => web::serve(a, port, inbox),
        Cmd::Producer { .. }
        | Cmd::Init { .. }
        | Cmd::Restore { .. }
        | Cmd::VerifyRestore { .. } => unreachable!(),
    }
}
