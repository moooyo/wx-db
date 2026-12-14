//! A single durable writer. Delivery, administration and maintenance must not
//! wait on a browser lock, projection catch-up or index initialization.
use crate::web;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::timeout,
};
use wx_db::{
    archive::ArchiveReader,
    transfer::{self, Reply},
    Archive,
};

#[derive(clap::Args)]
pub struct Options {
    /// Import immutable JSONL drops outside the archive.
    #[arg(long)]
    pub inbox: Option<PathBuf>,
    /// Enable the fixed, owner-local protection trigger.
    #[arg(long, requires = "protection_identity")]
    pub protection_repo: Option<PathBuf>,
    #[arg(long, requires = "protection_repo")]
    pub protection_identity: Option<PathBuf>,
    /// Seconds between integrity batches (off by default).
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..))]
    pub scrub_interval: Option<u32>,
    /// Refuse SIGHUP rebuilds at this many chat generations. Never removes one.
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..))]
    pub max_generations: Option<u32>,
    /// Filesystem reserve below which no new owner writes are admitted.
    #[arg(long,default_value_t=wx_db::capacity::DEFAULT_RESERVE)]
    pub reserve_bytes: u64,
}

enum Command {
    Deliver(Box<transfer::Request>, oneshot::Sender<Result<Reply>>),
    Scrub(Box<wx_db::scrub::Batch>, oneshot::Sender<Result<()>>),
    Status(oneshot::Sender<Result<Value>>),
    Append(Vec<Vec<u8>>, oneshot::Sender<Result<usize>>),
    Scan(Option<usize>),
    SampleWal(oneshot::Sender<bool>),
    ScrubPaused,
    Stop,
}

const WAL_SAMPLE_INTERVAL: Duration = Duration::from_secs(30);
const WAL_RETRY_WHEN_FULL: Duration = Duration::from_secs(1);

pub struct Socket {
    pub listener: UnixListener,
    path: PathBuf,
    inode: u64,
}
impl Socket {
    /// Call only while owning the archive directory lock.
    pub fn bind(path: PathBuf) -> Result<Self> {
        match fs::symlink_metadata(&path) {
            Ok(m) => {
                ensure!(m.file_type().is_socket(), "private socket path occupied");
                fs::remove_file(&path)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let listener = UnixListener::bind(&path)?;
        let inode = fs::symlink_metadata(&path)?.ino();
        let s = Self {
            listener,
            path,
            inode,
        };
        fs::set_permissions(&s.path, fs::Permissions::from_mode(0o600))?;
        Ok(s)
    }
}
impl Drop for Socket {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_socket() && m.ino() == self.inode)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

const STATUS: &[u8; 9] = b"status-1\n";
pub fn status(root: &Path) -> Result<Value> {
    let mut socket = UnixStream::connect(root.join("owner.sock")).context("start owner first")?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.write_all(STATUS)?;
    let mut reply = Vec::new();
    socket.take(16385).read_to_end(&mut reply)?;
    ensure!(reply.len() <= 16384, "oversized owner status");
    Ok(serde_json::from_slice(&reply)?)
}

async fn admin(socket: Socket, tx: mpsc::Sender<Command>) -> Result<()> {
    loop {
        let (mut stream, _) = socket.listener.accept().await?;
        let response = async {
            let mut data = [0; STATUS.len()];
            stream.read_exact(&mut data).await?;
            ensure!(data == *STATUS, "unknown owner request");
            let (reply, rx) = oneshot::channel();
            tx.send(Command::Status(reply))
                .await
                .map_err(|_| anyhow::anyhow!("owner offline"))?;
            let body = serde_json::to_vec(&rx.await??)?;
            stream.write_all(&body).await?;
            Ok::<_, anyhow::Error>(())
        };
        let _ = timeout(Duration::from_secs(4), response).await;
    }
}

// At most four sessions and one outstanding frame per session. A stalled
// sender cannot monopolize the accept loop or enqueue unbounded payloads.
async fn delivery(
    socket: Socket,
    identity: wx_db::archive::Identity,
    tx: mpsc::Sender<Command>,
) -> Result<()> {
    let mut sessions = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _=sessions.join_next(),if !sessions.is_empty()=>{},
            accepted=socket.listener.accept(),if sessions.len()<4=>{
                let (stream,_)=accepted?;
                let (input,output)=stream.into_split();
                let tx=tx.clone();let identity=identity.clone();
                sessions.spawn(async move {
                    let session=transfer::receive(identity,BufReader::new(input),output,move |req|{
                        let tx=tx.clone();async move {
                            let (reply,rx)=oneshot::channel();
                            tx.send(Command::Deliver(Box::new(req),reply)).await.map_err(|_|anyhow::anyhow!("owner offline"))?;
                            rx.await?
                        }
                    });
                    match timeout(Duration::from_secs(300),session).await {
                        Ok(Ok(()))=>{}, Ok(Err(_))=>eprintln!("Delivery session interrupted"),Err(_)=>eprintln!("Delivery session timed out"),
                    }
                });
            }
        }
    }
}

#[derive(Default)]
struct Progress {
    last_receipt_ms: Option<i64>,
    last_commit_ms: Option<i64>,
    transient_errors: u64,
    rejected: Option<usize>,
    inbox_failed: bool,
    scrub_failed: bool,
    archive_wal: Option<wx_db::wal::Sample>,
    archive_wal_failed: bool,
}

fn writer(
    mut a: Archive,
    mut rx: mpsc::Receiver<Command>,
    updates: watch::Sender<web::Notice>,
    web: watch::Receiver<web::Status>,
    protection: watch::Receiver<super::protected::Status>,
    wal_writes: watch::Sender<u64>,
) -> Result<()> {
    let mut progress = Progress::default();
    // Each sender waits for its result, including the inbox. The writer does
    // not wait for indexing or poll the disk when no commands are pending.
    while let Some(cmd) = rx.blocking_recv() {
        let mut refresh = false;
        let mut media = false;
        let changes_before = a.total_changes();
        match cmd {
            Command::Stop => break,
            Command::Status(reply) => {
                let status = (|| {
                    let protection = protection.borrow().clone();
                    let head = a.head()?;
                    let objects = a.object_revision()?;
                    Ok(json!({
                        "pid":std::process::id(),
                        "head":head, "object_revision":objects,
                        "since_live_strict":protection.strict_lag(head,objects),
                        "delivery_ready":true, "web":*web.borrow(),
                        "space":a.space_status()?, "scrub":a.scrub_status()?,
                        "pending_installs":a.pending_installs()?,
                        "last_receipt_ms":progress.last_receipt_ms,
                        "last_commit_ms":progress.last_commit_ms,
                        "transient_errors":progress.transient_errors,
                        "protection":protection.state, "live_protection":protection,
                        "inbox_failed":progress.inbox_failed,
                        "rejected_inputs":progress.rejected,
                        "scrub_failed":progress.scrub_failed,
                        "archive_wal":progress.archive_wal,
                        "archive_wal_failed":progress.archive_wal_failed
                    }))
                })();
                let _ = reply.send(status);
            }
            Command::Deliver(request, reply) => {
                // A probe can quarantine an existing copy without publishing
                // a new object or committing a fact. Notify, never acknowledge it.
                let before = a.health_revision().ok();
                let result = transfer::apply(&mut a, *request);
                let verified = result.as_ref().is_ok_and(Reply::published_object);
                media = verified || before != a.health_revision().ok();
                if verified || matches!(result, Ok(Reply::Facts { .. })) {
                    progress.last_receipt_ms = Some(wx_db::journal::schema::now_unix_ms());
                }
                refresh = matches!(&result,Ok(Reply::Facts{receipt}) if receipt.inserted>0);
                if matches!(result, Ok(Reply::TransientError { .. })) {
                    progress.transient_errors += 1;
                }
                let _ = reply.send(result);
            }
            Command::ScrubPaused => progress.scrub_failed = true,
            Command::Scrub(batch, reply) => {
                let result = a.health_revision().and_then(|before| {
                    let report = a.apply_scrub(*batch)?;
                    media = report.status.health_revision != before;
                    if !report.inconclusive.is_empty() {
                        eprintln!("Scrub: {} inconclusive checks", report.inconclusive.len());
                    }
                    Ok(())
                });
                progress.scrub_failed = result.is_err();
                let _ = reply.send(result);
            }
            Command::Append(lines, reply) => {
                let result = a.append(&lines).map(|r| r.inserted);
                refresh = result.as_ref().is_ok_and(|n| *n > 0);
                let _ = reply.send(result);
            }
            Command::Scan(rejected) => {
                progress.inbox_failed = rejected.is_none();
                if progress.rejected != rejected {
                    updates.send_modify(|n| n.rejected = rejected);
                }
                progress.rejected = rejected;
            }
            Command::SampleWal(reply) => {
                let needs_followup = match a.sample_wal() {
                    Ok(sample) => {
                        progress.archive_wal = Some(sample);
                        progress.archive_wal_failed = false;
                        sample.busy || sample.pending_frames > 0
                    }
                    Err(_) => {
                        if !progress.archive_wal_failed {
                            eprintln!("Archive WAL check failed");
                        }
                        progress.archive_wal = None;
                        progress.archive_wal_failed = true;
                        true
                    }
                };
                let _ = reply.send(needs_followup);
            }
        }
        if refresh || media {
            if refresh {
                progress.last_commit_ms = Some(wx_db::journal::schema::now_unix_ms());
            }
            updates.send_modify(|n| {
                if media {
                    n.media += 1;
                }
            });
        }
        if a.total_changes() != changes_before {
            wal_writes.send_modify(|n| *n = n.wrapping_add(1));
        }
    }
    Ok(())
}

// File discovery, parsing and retries are outside the writer. Await each
// committed batch before reading more; shutdown cannot strand a queued import.
async fn inbox_loop(
    path: PathBuf,
    reader: ArchiveReader,
    mut inbox: Option<wx_db::inbox::Inbox>,
    tx: mpsc::Sender<Command>,
) {
    let mut delay = 1;
    loop {
        let sender = tx.clone();
        let path = path.clone();
        let batch_reader = inbox.is_none().then(|| reader.archive().reader());
        let job = tokio::task::spawn_blocking(move || {
            let scan = (|| {
                if let Some(reader) = batch_reader {
                    inbox = Some(wx_db::inbox::Inbox::open(&path, reader?.archive())?);
                }
                inbox
                    .as_mut()
                    .context("inbox unavailable")?
                    .scan_batches(|batch| {
                        let (reply, rx) = oneshot::channel();
                        sender
                            .blocking_send(Command::Append(batch, reply))
                            .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
                        rx.blocking_recv()
                            .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?
                    })
            })();
            (inbox, scan)
        })
        .await;
        // A failed blocking task owns no live writer connection. Reopen the
        // inbox and replay immutable names; committed batches are idempotent.
        let (next, scan) =
            job.unwrap_or_else(|_| (None, Err(anyhow::anyhow!("inbox worker interrupted"))));
        inbox = next;
        if scan.is_ok() {
            delay = 1;
        } else {
            delay = (delay * 2).min(30);
        }
        if tx
            .send(Command::Scan(scan.ok().map(|s| s.rejected)))
            .await
            .is_err()
        {
            return;
        }
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
}

fn control(updates: watch::Sender<web::Notice>) -> Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut hup = signal(SignalKind::hangup())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        loop {
            tokio::select! {
                _=term.recv()=>return,
                _=interrupt.recv()=>return,
                _=hup.recv()=>updates.send_modify(|n|n.rebuild+=1),
            }
        }
    })
}

pub fn run(
    a: Archive,
    root: PathBuf,
    options: Options,
    port: Option<u16>,
    room: Option<String>,
    delivery_enabled: bool,
    standalone: bool,
) -> Result<()> {
    if let Some(r) = &room {
        ensure!(
            !r.trim().is_empty() && r != "global" && options.inbox.is_none(),
            "restricted views require a specific room and no inbox"
        );
    }
    let inbox = options
        .inbox
        .map(|path| -> Result<_> {
            let input = match wx_db::inbox::Inbox::open(&path, &a) {
                Ok(inbox) => Some(inbox),
                Err(_) if standalone && !path.try_exists()? => None,
                Err(e) => return Err(e),
            };
            Ok((path, a.reader()?, input))
        })
        .transpose()?;
    tokio::runtime::Runtime::new()?.block_on(async move {
        // Keep the lock through listener teardown, even on a headless shutdown
        // where the writer might finish before the last socket cleanup.
        let _lifetime = a.reader()?;
        let (tx, rx) = mpsc::channel(8);
        let (updates, notices) = watch::channel(web::Notice {
            max_generations: options.max_generations,
            ..Default::default()
        });
        let shutdown = control(updates.clone())?;
        tokio::pin!(shutdown);
        let (state, web_status) = watch::channel(web::Status::new(port));
        let mut tasks = tokio::task::JoinSet::new();
        if delivery_enabled {
            let socket = Socket::bind(transfer::socket(&root))?;
            tasks.spawn(delivery(socket, a.identity().clone(), tx.clone()));
        }
        if standalone {
            tasks.spawn(admin(Socket::bind(root.join("owner.sock"))?, tx.clone()));
        }
        let mut jobs: Vec<JoinHandle<()>> = Vec::new();
        let (wal_writes, wal_rx) = watch::channel(0u64);
        jobs.push(tokio::spawn(wal_loop(
            wal_rx,
            tx.clone(),
            WAL_SAMPLE_INTERVAL,
        )));
        if let Some((path, reader, input)) = inbox {
            jobs.push(tokio::spawn(inbox_loop(path, reader, input, tx.clone())));
        }
        if let Some(seconds) = options.scrub_interval {
            jobs.push(tokio::spawn(scrub_loop(a.reader()?, tx.clone(), seconds)));
        }
        let paths = options.protection_repo.zip(options.protection_identity);
        let (protection, protection_rx) = watch::channel(super::protected::Status::load(&a, &root));
        if let Some(paths) = paths {
            match super::protected::listen(&a, (root, paths), protection.clone(), standalone) {
                Ok(job) => jobs.push(job),
                Err(_) if standalone => {
                    protection.send_modify(|s| s.state = super::protected::State::Unavailable);
                }
                Err(e) => return Err(e),
            }
        }
        let view = match port.map(|_| a.reader()).transpose() {
            Ok(reader) => reader,
            Err(_) if standalone => {
                state.send_modify(|s| s.unavailable());
                None
            }
            Err(e) => return Err(e),
        };
        let writer_updates = updates.clone();
        let mut worker = tokio::task::spawn_blocking(move || {
            writer(a, rx, writer_updates, web_status, protection_rx, wal_writes)
        });
        if standalone {
            eprintln!("Archive owner ready (private local delivery)");
        }
        let browser_status = state.clone();
        let mut browser = tokio::spawn(async move {
            match (view, port) {
                (Some(reader), Some(port)) => {
                    web::run(reader, port, room, standalone, notices, state).await
                }
                _ => std::future::pending().await,
            }
        });
        let mut browser_joined = false;
        let mut writer_joined = false;
        let result = loop {
            tokio::select! {
                _=&mut shutdown=>break Ok(()),
                failure=tasks.join_next(),if !tasks.is_empty()=>break match failure {
                    Some(Ok(Err(e)))=>Err(e),_=>Err(anyhow::anyhow!("private listener stopped"))
                },
                result=&mut worker=>{writer_joined=true;break match result {
                    Ok(Err(e))=>Err(e),_=>Err(anyhow::anyhow!("archive writer stopped"))
                };},
                result=&mut browser,if !browser_joined=>{
                    browser_joined=true;
                    if !standalone {break result.context("browser failed").and_then(|r|r);}
                    browser_status.send_modify(|s|s.unavailable());
                    eprintln!("Browser stopped; archive delivery remains available");
                }
            }
        };
        updates.send_modify(|n| n.stop = true);
        tasks.shutdown().await;
        for job in jobs {
            job.abort();
            let _ = job.await;
        }
        if !writer_joined {
            let _ = tx.send(Command::Stop).await;
            worker.await??;
        }
        if !browser_joined
            && (port.is_none()
                || timeout(Duration::from_secs(10), &mut browser)
                    .await
                    .is_err())
        {
            browser.abort();
        }
        result
    })
}

// Exactly one batch in flight; neither hashing nor waiting occupies the owner.
async fn scrub_loop(reader: ArchiveReader, tx: mpsc::Sender<Command>, seconds: u32) {
    let mut paused = false;
    loop {
        tokio::time::sleep(Duration::from_secs(seconds.into())).await;
        let batch_reader = reader.archive().reader();
        let result = tokio::task::spawn_blocking(move || {
            let reader = batch_reader?;
            let _lease = reader.archive().maintenance(1024 * 1024)?;
            reader.plan_scrub(32, 64 * 1024 * 1024)?.check()
        })
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("scrub worker interrupted")));
        let batch = match result {
            Ok(b) => b,
            Err(_) => {
                if !paused {
                    eprintln!("Scrub paused; check storage and space");
                    if tx.send(Command::ScrubPaused).await.is_err() {
                        return;
                    }
                    paused = true;
                }
                continue;
            }
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        if tx
            .send(Command::Scrub(Box::new(batch), reply))
            .await
            .is_err()
        {
            return;
        }
        match rx.await {
            Ok(Ok(())) => {
                if paused {
                    eprintln!("Scrub resumed");
                }
                paused = false;
            }
            Ok(Err(_)) => {
                if !paused {
                    eprintln!("Scrub deferred");
                }
                paused = true;
            }
            Err(_) => return,
        }
    }
}

// Low-frequency passive WAL sampling through the existing writer queue.
// Sleeps without timers when idle and clean; samples on the first write and at
// most once per `interval` while writes arrive or WAL backlog/errors remain.
async fn wal_loop(mut writes: watch::Receiver<u64>, tx: mpsc::Sender<Command>, interval: Duration) {
    let mut last_sample: Option<tokio::time::Instant> = None;
    let mut sampled_gen = 0;
    let mut followup = false;
    loop {
        let current_gen = *writes.borrow_and_update();
        let dirty = current_gen != sampled_gen;
        if !dirty && !followup {
            if writes.changed().await.is_err() {
                return;
            }
            continue;
        }
        if let Some(prev) = last_sample {
            let next_due = prev + interval;
            if tokio::time::Instant::now() < next_due {
                tokio::time::sleep_until(next_due).await;
            }
        }
        let target_gen = *writes.borrow_and_update();
        let (reply, rx) = oneshot::channel();
        match tx.try_send(Command::SampleWal(reply)) {
            Ok(()) => match rx.await {
                Ok(needs_followup) => {
                    last_sample = Some(tokio::time::Instant::now());
                    sampled_gen = target_gen;
                    followup = needs_followup;
                }
                Err(_) => return,
            },
            Err(mpsc::error::TrySendError::Full(_)) => {
                tokio::time::sleep(WAL_RETRY_WHEN_FULL).await;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return,
        }
    }
}
