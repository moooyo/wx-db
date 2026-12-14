use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};
use wx_db::protection::Profile;
use wx_db::{
    contacts::Options,
    search::{Filter, Search},
    Archive, Catalog, Fact,
};
mod media_http;
mod owner;
mod protected;
mod received;
mod relay;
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
    /// Inspect one owner-supplied UTF-8 push XML file offline; no archive is opened.
    ParsePush {
        input: PathBuf,
    },
    /// Interpret a previously archived push by immutable observation UID, without fetching pages.
    PushItems {
        uid: String,
    },
    /// Preserve an owner-saved page and its static interpretation without fetching URLs.
    ImportHtml {
        input: PathBuf,
        /// Import a restricted multipart/related MHTML page and local images instead of bare HTML.
        #[arg(long)]
        mhtml: bool,
        #[arg(long)]
        publisher: String,
        #[arg(long)]
        publication: String,
        #[arg(long)]
        capture: String,
        #[arg(long)]
        observed_ms: i64,
        #[arg(long)]
        editorial_order: Option<i64>,
        /// Owner attests the source body is complete. Preview and notice pages remain ineligible.
        #[arg(long)]
        attested_full: bool,
        #[arg(long, requires = "item")]
        push_uid: Option<String>,
        /// Zero-based candidate order in push-items, not a publisher identifier.
        #[arg(long, requires = "push_uid")]
        item: Option<usize>,
    },
    /// Return the preserved static document JSON for one immutable capture.
    ReadCapture {
        uid: String,
    },
    /// List captures under an explicit publisher-scoped article identity.
    ArticleHistory {
        publisher: String,
        publication: String,
    },
    /// Assert supplied original bytes belong to this exact illustration position.
    BindIllustration {
        uid: String,
        slot: String,
        input: PathBuf,
        #[arg(long)]
        observed_ms: i64,
    },
    /// Browse or search selected offline articles, independently of chat.
    ArticleSearch(wx_db::article_search::ArticleQuery),
    /// Check one resumable batch of published originals.
    Scrub {
        #[arg(long, default_value_t = 32)]
        limit: usize,
        /// Soft budget: a single larger file runs alone.
        #[arg(long, default_value_t = 64 * 1024 * 1024)]
        max_bytes: u64,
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
    /// Handle a pinned duplex delivery session over stdin/stdout.
    ReceiveStream {
        /// Relay to the running owner or serve --delivery.
        #[arg(long)]
        live: bool,
    },
    /// Output original envelopes in archive sequence order.
    Export,
    /// Inspect one observation and its stable record anchor.
    Fact {
        uid: String,
    },
    /// Advance catalog and lexical reader from their own durable cuts.
    Sync,
    /// Report chat generation space without opening or rebuilding a view.
    Generations,
    /// Build a new catalog generation, then regenerate lexical search.
    Rebuild {
        /// Refuse another build at this many chat generations. Never removes one.
        #[arg(long, value_parser=clap::value_parser!(u32).range(1..))]
        max_generations: Option<u32>,
    },
    /// Recompute one room from raw observations and verify its catalog projection.
    AuditRoom {
        room: String,
    },
    /// Check durable inputs and the pending read-model state.
    Status,
    /// Count placements, unavailable objects and recognition gaps for imported records.
    Coverage,
    /// Show original slots, selected recognition outputs, and timed segments.
    Media {
        handle: String,
    },
    /// Check source envelopes, object bytes, and missing references.
    Audit,
    /// Scan registered bytes and filesystem entries in both directions without deletion.
    Custody,
    /// Export a fenced repair request for a quarantined original.
    RepairRequest {
        hash: String,
    },
    /// Verify replacement bytes against the active request and retain damaged evidence.
    Repair {
        request: PathBuf,
        input: PathBuf,
    },
    /// Stream an original object into the local vault.
    Put {
        input: PathBuf,
    },
    /// Write one original object to standard output.
    Object {
        hash: String,
    },
    /// Create an encrypted point (strict unless --salvage is specified) in an owner-selected incremental repository.
    Protect {
        /// Preserve healthy data despite explicitly unresolved positions or quarantines.
        #[arg(long)]
        salvage: bool,
        #[arg(required_unless_present = "live", conflicts_with = "live")]
        repository: Option<PathBuf>,
        #[arg(long, required_unless_present = "live", conflicts_with = "live")]
        identity: Option<PathBuf>,
        /// Ask a configured local owner to run its preselected backup, no paths sent.
        #[arg(long)]
        live: bool,
    },
    /// Verify one externally pinned point without a live archive or previous point.
    VerifyPoint {
        /// Require the incomplete profile, never treat it as a strict point.
        #[arg(long)]
        salvage: bool,
        /// Publish a private plaintext JSONL exception ledger to a new file after verification.
        #[arg(long, requires = "salvage")]
        gap_report: Option<PathBuf>,
        repository: PathBuf,
        point: String,
        #[arg(long)]
        identity: PathBuf,
    },
    /// Check one original in a pinned point without certifying unrelated members.
    VerifyMember {
        /// Also require a current recorded drill in --root for this exact pin.
        #[arg(long)]
        drill_id: Option<String>,
        repository: PathBuf,
        point: String,
        hash: String,
        #[arg(long)]
        identity: PathBuf,
    },
    /// Replace one quarantined copy from an exact encrypted point using a current ticket.
    RepairFromPoint {
        request: PathBuf,
        repository: PathBuf,
        point: String,
        #[arg(long)]
        identity: PathBuf,
    },
    /// Restore to temporary storage and check projections and captured documents.
    DrillPoint {
        /// Persist the result as a new observation in the matching source --root.
        #[arg(long)]
        record: bool,
        repository: PathBuf,
        point: String,
        #[arg(long)]
        identity: PathBuf,
        /// Operator-supplied recovery domain label, not verified independence.
        #[arg(long)]
        domain: String,
        #[arg(long)]
        valid_seconds: u32,
    },
    /// Inspect historical drill evidence, expiry and revocation (not current storage health).
    DrillStatus {
        drill_id: String,
    },
    /// Permanently mark one recorded drill as withdrawn without deleting its history.
    RevokeDrill {
        drill_id: String,
        #[arg(long)]
        reason: String,
    },
    /// Fully verify two points and compare exact fact and logical object membership.
    DiffPoints {
        /// The first point is an incomplete salvage cut.
        #[arg(long)]
        before_salvage: bool,
        /// The second point is an incomplete salvage cut.
        #[arg(long)]
        after_salvage: bool,
        repository: PathBuf,
        before: String,
        after: String,
        #[arg(long)]
        identity: PathBuf,
    },
    /// Verify and restore a full encrypted point to an empty --root, rebuilding views.
    RestorePoint {
        /// Explicitly restore an incomplete point with its outstanding obligations.
        #[arg(long)]
        salvage: bool,
        repository: PathBuf,
        point: String,
        #[arg(long)]
        identity: PathBuf,
    },
    /// Backup to an empty local directory. The resulting bundle is NOT encrypted.
    Backup {
        destination: PathBuf,
    },
    /// Check a bundle without rebuilding views. Missing references return non-success.
    VerifyBundle {
        bundle: PathBuf,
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
    #[cfg(feature = "ledger")]
    Ledger,
    /// Export confirmed accounting results to stdout.
    #[cfg(feature = "ledger")]
    LedgerExport {
        #[arg(value_enum)]
        format: LedgerFormat,
    },
    /// Run the private archive writer. No HTTP or projections unless --web-port is supplied.
    Owner {
        #[arg(long)]
        web_port: Option<u16>,
        #[command(flatten)]
        supervision: owner::Supervision,
        #[command(flatten)]
        options: owner::Options,
    },
    /// Read local owner progress and physical admission state without opening Catalog.
    OwnerStatus {
        /// Read process-local supervision only, without waiting for the writer.
        #[arg(long)]
        supervision: bool,
    },
    /// Loopback UI, optionally following an owner-controlled drop directory.
    Serve {
        #[arg(long, default_value_t = 8787)]
        port: u16,
        #[arg(long, conflicts_with = "room")]
        delivery: bool,
        #[command(flatten)]
        options: owner::Options,
        /// Restrict all browser reads to one room. Not authentication.
        #[arg(long,conflicts_with_all=["protection_repo","protection_identity","scrub_interval","inbox"])]
        room: Option<String>,
    },
}
#[cfg(feature = "ledger")]
#[derive(clap::ValueEnum, Clone)]
enum LedgerFormat {
    Csv,
    Beancount,
}
#[derive(Subcommand)]
enum ProducerCommand {
    /// Observe a local snapshot of source rows (JSONL).
    Observe { input: PathBuf },
    /// Preserve one inline UTF-8 push XML record without fetching any links.
    CapturePush {
        input: PathBuf,
        #[arg(long)]
        namespace: String,
        #[arg(long)]
        schema: String,
        #[arg(long)]
        generation: String,
        #[arg(long)]
        record: String,
    },
    /// Atomically record one bounded inventory and its declared coverage.
    Inventory { input: PathBuf },
    /// Inspect producer range history and emit replayable coverage observations when requested.
    Coverage {
        #[arg(long)]
        facts: bool,
        /// List rejected range UIDs separately from rejected message observations.
        #[arg(long, conflicts_with = "facts")]
        rejections: bool,
    },
    /// Persist a replacement stream exclusion list before any new observations are written.
    Policy {
        #[arg(long, required_unless_present = "clear", conflicts_with = "clear")]
        exclude: Vec<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Resolve the observation UID of the last captured version, even after receipt.
    Head {
        generation: String,
        stream: String,
        record: String,
    },
    /// Stage a retained original. Use --slot for a typed resource list.
    Stage {
        observation: String,
        input: PathBuf,
        #[arg(long)]
        slot: Option<String>,
    },
    /// Send facts and staged originals to a pinned destination through a trusted command.
    Push(relay::Push),
    /// Stream previously confirmed bytes for a trusted repair request to stdout.
    RepairSource {
        request: PathBuf,
        #[arg(long)]
        destination: String,
        #[arg(long)]
        incarnation: String,
    },
    /// Read one delivery batch; no journal deletion occurs here.
    Batch,
    /// Inspect delivery backlog and coverage without acknowledging anything.
    Status {
        /// Scan retained history for 7/30-day logical growth estimates.
        #[arg(long)]
        forecast: bool,
    },
    /// Persist explicit retention limits in bytes. Never deletes data.
    Budget {
        /// Total fact allowance including the metadata reserve.
        #[arg(long)]
        max_fact_bytes: Option<u64>,
        /// Distinct staged content, including acknowledged copies.
        #[arg(long)]
        max_object_bytes: Option<u64>,
        /// Held inside the fact allowance; physical writes always reserve at least 256 MiB.
        #[arg(long)]
        metadata_reserve_bytes: Option<u64>,
    },
    /// Check journal integrity, logical usage counters, retained payloads and staged bytes.
    Audit,
    /// List rejected observations; these are not receipts.
    Rejections,
    /// Retry one rejected observation after resolving its conflict; never acknowledge it here.
    Requeue { uid: String },
    /// List deferred media obligations for the active destination, in ID order.
    Failures {
        #[arg(long,default_value_t=50,value_parser=clap::value_parser!(u16).range(1..=500))]
        limit: u16,
        /// Continue after the last obligation ID in the previous response.
        #[arg(long)]
        after: Option<String>,
    },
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
    let _guard = if matches!(
        op,
        ProducerCommand::Reoffer { .. }
            | ProducerCommand::Requeue { .. }
            | ProducerCommand::RepairSource { .. }
            | ProducerCommand::Batch
            | ProducerCommand::Confirm { .. }
    ) {
        Some(journal.sender_lock()?)
    } else {
        None
    };
    match op {
        ProducerCommand::CapturePush {
            input,
            namespace,
            schema,
            generation,
            record,
        } => received::capture(
            &mut journal,
            &input,
            &namespace,
            &schema,
            &generation,
            &record,
        ),
        ProducerCommand::Push(args) => args.run(&mut journal),
        ProducerCommand::Head {
            generation,
            stream,
            record,
        } => output(
            journal
                .record_head(&generation, &stream, &record)?
                .context("unknown source record")?,
        ),
        ProducerCommand::Stage {
            observation,
            input,
            slot,
        } => output(journal.stage_resource(&observation, slot.as_deref(), &input)?),
        ProducerCommand::Observe { input } => output(
            json!({"captured":delivery::capture(&mut journal,BufReader::new(File::open(input)?))?}),
        ),
        ProducerCommand::RepairSource {
            request,
            destination,
            incarnation,
        } => {
            let mut file =
                journal.repair_source(&read_request(&request)?, &destination, &incarnation)?;
            io::copy(&mut file, &mut io::stdout().lock())?;
            Ok(())
        }
        ProducerCommand::Status { forecast } => {
            output(journal.diagnostics_with_forecast(forecast)?)
        }
        ProducerCommand::Budget {
            max_fact_bytes,
            max_object_bytes,
            metadata_reserve_bytes,
        } => output(journal.update_space_budget(
            max_fact_bytes,
            max_object_bytes,
            metadata_reserve_bytes,
        )?),
        ProducerCommand::Audit => {
            let report = journal.audit()?;
            output(&report)?;
            ensure!(report.issues.is_empty(), "journal integrity issues");
            Ok(())
        }
        ProducerCommand::Rejections => output(journal.rejected_items()?),
        ProducerCommand::Requeue { uid } => {
            let mut requeued = journal.requeue_rejected(std::slice::from_ref(&uid))?;
            if requeued == 0 {
                requeued = journal.requeue_coverage(&uid)?;
            }
            output(json!({"requeued":requeued}))
        }
        ProducerCommand::Failures { after, limit } => {
            output(journal.failed_uploads(after.as_deref(), limit)?)
        }
        ProducerCommand::Inventory { input } => {
            let mut raw = Vec::new();
            File::open(input)?
                .take(16 * 1024 * 1024 + 1)
                .read_to_end(&mut raw)?;
            ensure!(
                raw.len() <= 16 * 1024 * 1024,
                "inventory exceeds size budget"
            );
            output(delivery::inventory(&mut journal, &raw)?)
        }
        ProducerCommand::Policy { exclude, .. } => {
            ensure!(
                exclude
                    .iter()
                    .all(|s| !s.trim().is_empty() && s.trim() == s),
                "invalid stream"
            );
            journal.set_capture_policy(wx_db::journal::CapturePolicy {
                excluded_relations: exclude,
            })?;
            output(journal.capture_policy())
        }
        ProducerCommand::Coverage { facts, rejections } => {
            if rejections {
                output(journal.coverage_rejections()?)
            } else if facts {
                delivery::write_coverage(&journal, BufWriter::new(io::stdout().lock()))
            } else {
                output(journal.coverage_ranges(None)?)
            }
        }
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
fn read_request(path: &Path) -> Result<wx_db::custody::RepairRequest> {
    let mut bytes = Vec::new();
    File::open(path)?.take(16385).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 16384, "oversized repair request");
    Ok(serde_json::from_slice(&bytes)?)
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
        inventory.is_complete(),
        "restored cut has missing objects or unresolved resource claims"
    );
    Ok(())
}
fn profile(salvage: bool) -> Profile {
    if salvage {
        Profile::Salvage
    } else {
        Profile::Strict
    }
}

fn main() -> Result<()> {
    let Cli { root, cmd } = Cli::parse();
    match cmd {
        Cmd::OwnerStatus { supervision } => return output(owner::status(&root, supervision)?),
        Cmd::Producer {
            account,
            producer,
            operation,
        } => return run_producer(&root, &account, &producer, operation),
        Cmd::ParsePush { input } => return received::inspect(&input),
        Cmd::ReceiveStream { live } => return relay::receive(&root, live),
        Cmd::Init { account } => return output(Archive::init(&root, &account)?.identity()),
        Cmd::Protect {
            repository,
            identity,
            live,
            salvage,
        } => {
            let mode = profile(salvage);
            if live {
                return output(protected::trigger(&root, mode)?);
            }
            return output(Archive::open(&root)?.reader()?.protect_as(
                &repository.context("missing repository")?,
                &identity.context("missing identity")?,
                mode,
            )?);
        }
        Cmd::DrillPoint {
            record,
            repository,
            point,
            identity,
            domain,
            valid_seconds,
        } => {
            if record {
                return output(Archive::open(&root)?.record_drill(
                    &repository,
                    &point,
                    &identity,
                    &domain,
                    valid_seconds,
                )?);
            }
            return output(wx_db::protection::drill(
                &repository,
                &point,
                &identity,
                &domain,
                valid_seconds,
            )?);
        }
        Cmd::DiffPoints {
            repository,
            before,
            after,
            identity,
            before_salvage,
            after_salvage,
        } => {
            return output(wx_db::protection::diff_as(
                &repository,
                (&before, profile(before_salvage)),
                (&after, profile(after_salvage)),
                &identity,
            )?)
        }
        Cmd::VerifyMember {
            drill_id,
            repository,
            point,
            identity,
            hash,
        } => {
            if let Some(id) = drill_id {
                return output(Archive::open(&root)?.check_drill_member(
                    &id,
                    &repository,
                    &point,
                    &identity,
                    &hash,
                )?);
            }
            return output(wx_db::protection::verify_member(
                &repository,
                &point,
                &identity,
                &hash,
            )?);
        }
        Cmd::VerifyPoint {
            repository,
            point,
            identity,
            salvage,
            gap_report,
        } => {
            let report = if salvage {
                wx_db::protection::verify_salvage(
                    &repository,
                    &point,
                    &identity,
                    gap_report.as_deref(),
                )?
            } else {
                wx_db::protection::verify(&repository, &point, &identity)?
            };
            return output(report);
        }
        Cmd::RestorePoint {
            repository,
            point,
            identity,
            salvage,
        } => {
            let (a, report) = wx_db::protection::restore_as(
                &repository,
                &point,
                &identity,
                &root,
                profile(salvage),
            )?;
            if salvage {
                eprintln!(
                    "Incomplete recovery: review the gap report and repair missing originals."
                );
            }
            let catalog = Catalog::open(&a)?;
            let search = Search::open(&a, &catalog)?;
            output(json!({"restored":a.identity(),"verified":report,"search_cut":search.seq()}))?;
            return Ok(());
        }
        Cmd::Restore { bundle } => return restore(&bundle, &root),
        Cmd::VerifyBundle { bundle } => {
            let point = Archive::verify_bundle(&bundle)?;
            output(&point)?;
            return point.require_complete();
        }
        Cmd::VerifyRestore { bundle } => {
            let temp = tempfile::tempdir()?;
            return restore(&bundle, &temp.path().join("restored"));
        }
        _ => {}
    }
    let mut a = match &cmd {
        Cmd::Owner { options, .. } | Cmd::Serve { options, .. } => {
            Archive::open_owner(&root, options.reserve_bytes)?
        }
        Cmd::Rebuild { .. } => Archive::open_owner(&root, wx_db::capacity::DEFAULT_RESERVE)?,
        _ => Archive::open(&root)?,
    };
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
        Cmd::PushItems { uid } => received::inspect_fact(&a, &uid),
        Cmd::ImportHtml {
            input,
            mhtml,
            publisher,
            publication,
            capture,
            observed_ms,
            editorial_order,
            attested_full,
            push_uid,
            item,
        } => {
            let origin = wx_db::snapshots::Origin {
                publisher,
                publication,
                capture,
                observed_ms,
                editorial_order,
                attested_full,
                push_uid,
                item,
            };
            let limit = if mhtml {
                wx_db::mhtml::MAX_INPUT_BYTES
            } else {
                wx_db::article::MAX_INPUT_BYTES
            };
            let mut bytes = Vec::new();
            File::open(input)?
                .take(limit as u64 + 1)
                .read_to_end(&mut bytes)?;
            if mhtml {
                output(a.capture_mhtml(origin, &bytes)?)
            } else {
                output(a.capture_html(origin, &bytes)?)
            }
        }
        Cmd::ReadCapture { uid } => output(a.reading(&uid)?),
        Cmd::ArticleHistory {
            publisher,
            publication,
        } => output(a.article_history(&publisher, &publication)?),
        Cmd::BindIllustration {
            uid,
            slot,
            input,
            observed_ms,
        } => {
            let mut bytes = Vec::new();
            File::open(input)?
                .take(32 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)?;
            output(json!({"hash":a.bind_illustration(&uid,&slot,observed_ms,&bytes)?}))
        }
        Cmd::Export => a.export(BufWriter::new(io::stdout().lock())),
        Cmd::Fact { uid } => {
            let bytes = a.raw(&uid)?.context("observation not found")?;
            let f = Fact::parse(&bytes)?;
            output(json!({"anchor":f.anchor(),"fact":serde_json::from_slice::<Value>(&bytes)?}))
        }
        Cmd::AuditRoom { room } => output(Catalog::open(&a)?.audit_room(&a, &room)?),
        Cmd::ArticleSearch(q) => {
            output(wx_db::article_search::ArticleSearch::open(&a)?.run(&a.reader()?, &q)?)
        }
        Cmd::Scrub { limit, max_bytes } => {
            let report = a.scrub(limit, max_bytes)?;
            output(&report)?;
            ensure!(
                report.status.quarantined == 0 && report.status.progress.errors == 0,
                "quarantined objects or inconclusive checks; inspect scrub status"
            );
            Ok(())
        }
        Cmd::Audit => {
            let inv = a.audit()?;
            output(&inv)?;
            ensure!(
                inv.is_complete(),
                "missing referenced objects or unresolved resource claims"
            );
            Ok(())
        }
        Cmd::Custody => {
            let result = a.custody()?;
            output(&result)?;
            ensure!(result.clean(), "unresolved object custody");
            Ok(())
        }
        Cmd::DrillStatus { drill_id } => output(a.drill_status(&drill_id)?),
        Cmd::RevokeDrill { drill_id, reason } => output(a.revoke_drill(&drill_id, &reason)?),
        Cmd::RepairRequest { hash } => output(a.repair_request(&hash)?),
        Cmd::RepairFromPoint {
            request,
            repository,
            point,
            identity,
        } => {
            output(a.repair_from_point(&read_request(&request)?, &repository, &point, &identity)?)
        }
        Cmd::Repair { request, input } => {
            let req = read_request(&request)?;
            if input == Path::new("-") {
                output(a.repair(&req, io::stdin().lock())?)
            } else {
                output(a.repair(&req, File::open(input)?)?)
            }
        }
        Cmd::Put { input } => output(a.put_object(File::open(input)?)?),
        Cmd::Object { hash } => {
            io::copy(&mut a.object(&hash)?, &mut io::stdout().lock())?;
            Ok(())
        }
        Cmd::Backup { destination } => output(a.backup_point(&destination)?),
        Cmd::Generations => output(a.generations()?),
        Cmd::Rebuild { max_generations } => {
            let (catalog, index, _) =
                wx_db::publication::Candidate::build_limited(a.reader()?, max_generations)?
                    .publish(&a)?;
            output(
                json!({"archive":a.identity(),"head":a.head()?,"catalog":catalog.health()?,"epoch":catalog.epoch,"search_cut":index.seq()}),
            )
        }
        Cmd::Coverage => {
            let catalog = Catalog::open(&a)?;
            // Quarantined documents are known only after the index consumes this cut.
            Search::open(&a, &catalog)?;
            output(catalog.coverage(&a)?)
        }
        Cmd::Media { handle } => output(Catalog::open(&a)?.media(&a.reader()?, &handle)?),
        Cmd::Sync => publish(&a, &Catalog::open(&a)?),
        Cmd::Status => output(
            json!({"archive":a.identity(),"head":a.head()?,"object_revision":a.object_revision()?,"scrub":a.scrub_status()?,"quarantined_objects":a.quarantined_count()?,"pending_installs":a.pending_installs()?,"coverage_revision":a.coverage_revision()?,"catalog_after_catch_up":Catalog::open(&a)?.health()?}),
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
        #[cfg(feature = "ledger")]
        Cmd::Ledger => output(a.ledger()?),
        #[cfg(feature = "ledger")]
        Cmd::LedgerExport { format } => {
            let report = a.ledger()?;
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
        Cmd::Suggest { pairs, filter } => {
            let reviewed: Vec<(String, String)> =
                serde_json::from_reader(BufReader::new(File::open(pairs)?))?;
            let c = Catalog::open(&a)?;
            let s = Search::open(&a, &c)?;
            output(wx_db::suggestions::alternatives(
                &s, &c, &filter, &reviewed,
            )?)
        }
        Cmd::Owner {
            web_port,
            options,
            supervision,
        } => owner::run(a, root, options, web_port, None, true, Some(supervision)),
        Cmd::Serve {
            port,
            options,
            room,
            delivery,
        } => owner::run(a, root, options, Some(port), room, delivery, None),
        Cmd::OwnerStatus { .. }
        | Cmd::Protect { .. }
        | Cmd::DrillPoint { .. }
        | Cmd::DiffPoints { .. }
        | Cmd::VerifyPoint { .. }
        | Cmd::VerifyMember { .. }
        | Cmd::RestorePoint { .. }
        | Cmd::ParsePush { .. }
        | Cmd::ReceiveStream { .. }
        | Cmd::Producer { .. }
        | Cmd::Init { .. }
        | Cmd::Restore { .. }
        | Cmd::VerifyBundle { .. }
        | Cmd::VerifyRestore { .. } => unreachable!(),
    }
}
