//! Warm SQLite read connection pool and Single-Writer Actor runtime.
use super::*;

const READ_POOL_SIZE: usize = 6;

type WriteJob = Box<dyn FnOnce(std::result::Result<&mut ArchiveDb, &str>) + Send + 'static>;

enum WriteCmd {
    Run(WriteJob),
    Shutdown,
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Bounded pool of warm read-only SQLite WAL connections.
///
/// Keeping warm idle read-only handles eliminates per-request connection setup / schema parsing
/// and avoids repeated SQLite schema reload overhead under concurrent Web UI traffic.
pub(super) struct ReadPool {
    root: PathBuf,
    conns: Mutex<Vec<(ArchiveDb, i64)>>,
    sem: Arc<tokio::sync::Semaphore>,
}

pub(super) struct PooledReadDb {
    pool: Arc<ReadPool>,
    conn: Option<ArchiveDb>,
    pub(super) last_data_version: i64,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl std::ops::Deref for PooledReadDb {
    type Target = ArchiveDb;

    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("pooled read db present")
    }
}

impl Drop for PooledReadDb {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if let Ok(mut guard) = self.pool.conns.lock() {
                if guard.len() < READ_POOL_SIZE {
                    guard.push((conn, self.last_data_version));
                }
            }
        }
    }
}

impl ReadPool {
    pub(super) fn new(root: PathBuf, initial_conn: ArchiveDb) -> Arc<Self> {
        let dv = initial_conn.data_version().unwrap_or(0);
        let mut conns = Vec::with_capacity(READ_POOL_SIZE);
        conns.push((initial_conn, dv));
        Arc::new(Self {
            root,
            conns: Mutex::new(conns),
            sem: Arc::new(tokio::sync::Semaphore::new(READ_POOL_SIZE)),
        })
    }

    pub(super) async fn acquire(self: &Arc<Self>) -> Result<PooledReadDb> {
        let permit = self
            .sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("read pool closed"))?;
        let existing = self.conns.lock().expect("read pool lock").pop();
        let (conn, last_data_version) = match existing {
            Some(pair) => pair,
            None => {
                let root = self.root.clone();
                tokio::task::spawn_blocking(move || -> Result<(ArchiveDb, i64)> {
                    let db = ArchiveDb::open_readonly(&root)?;
                    let dv = db.data_version().unwrap_or(0);
                    Ok((db, dv))
                })
                .await
                .context("read pool open task panicked")??
            }
        };
        Ok(PooledReadDb {
            pool: Arc::clone(self),
            conn: Some(conn),
            last_data_version,
            _permit: permit,
        })
    }
}

/// Dedicated single-writer OS thread serializing all HTTP mutations, sync commits, and in-process
/// maintenance commits. Keeps one persistent warm `ArchiveDb` handle (preserving SQLite's 32 MiB
/// page cache and prepared statements) for the lifetime of the server daemon.
#[derive(Clone)]
pub(super) struct WriteActor {
    tx: std::sync::mpsc::SyncSender<WriteCmd>,
    handle: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
}

impl WriteActor {
    pub(super) fn spawn(root: PathBuf) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<WriteCmd>(64);
        let handle = std::thread::Builder::new()
            .name("wx-db-writer".into())
            .spawn(move || {
                let mut db: Option<ArchiveDb> = None;
                while let Ok(cmd) = rx.recv() {
                    let job = match cmd {
                        WriteCmd::Run(job) => job,
                        WriteCmd::Shutdown => break,
                    };
                    if db.is_none() {
                        match ArchiveDb::open(&root) {
                            Ok(opened) => db = Some(opened),
                            Err(e) => {
                                let msg = format!("{e:#}");
                                job(Err(&msg));
                                continue;
                            }
                        }
                    }
                    if let Some(conn) = db.as_mut() {
                        job(Ok(conn));
                    }
                }
            })
            .context("failed to spawn wx-db Single-Writer Actor thread")?;
        Ok(Self {
            tx,
            handle: Arc::new(Mutex::new(Some(handle))),
        })
    }

    pub(super) async fn run<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut ArchiveDb) -> Result<T> + Send + 'static,
    {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel::<Result<T>>();
        let job: WriteJob = Box::new(move |db_res| {
            let out = match db_res {
                Ok(db) => {
                    let caught =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(db)));
                    match caught {
                        Ok(res) => res,
                        Err(payload) => {
                            if !db.conn().is_autocommit() {
                                let _ = db.conn().execute_batch("ROLLBACK;");
                            }
                            let msg = panic_payload_message(payload);
                            eprintln!("wx-db-writer job panicked (recovered): {msg}");
                            Err(anyhow::anyhow!("write job panicked: {msg}"))
                        }
                    }
                }
                Err(msg) => Err(anyhow::anyhow!("failed to open archive for write: {msg}")),
            };
            let _ = reply_tx.send(out);
        });
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || tx.send(WriteCmd::Run(job)))
            .await
            .context("write enqueue task panicked")?
            .map_err(|_| anyhow::anyhow!("Single-Writer Actor thread exited unexpectedly"))?;
        reply_rx
            .await
            .context("Single-Writer Actor dropped reply channel")?
    }

    pub(super) async fn shutdown(&self) {
        let tx = self.tx.clone();
        let _ = tokio::task::spawn_blocking(move || tx.send(WriteCmd::Shutdown)).await;
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = tokio::task::spawn_blocking(move || h.join()).await;
        }
    }
}

#[cfg(test)]
mod write_actor_tests {
    use super::*;

    #[tokio::test]
    async fn write_actor_survives_panicking_job_and_rolls_back_tx() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let _init = ArchiveDb::init(tmp.path(), "personal")?;
        drop(_init);

        let actor = WriteActor::spawn(tmp.path().to_path_buf())?;

        // Open an explicit SQLite transaction and panic before committing.
        let panic_res: Result<()> = actor
            .run(|db| {
                db.conn().execute_batch("BEGIN IMMEDIATE;")?;
                panic!("simulated write actor panic");
            })
            .await;
        let err = panic_res.expect_err("panicking job should return Err");
        assert!(
            err.to_string()
                .contains("write job panicked: simulated write actor panic"),
            "unexpected error: {err:#}"
        );

        // Writer thread stays alive and rolls back the interrupted transaction.
        let autocommit = actor.run(|db| Ok(db.conn().is_autocommit())).await?;
        assert!(
            autocommit,
            "open transaction should have been rolled back after panic"
        );

        actor.shutdown().await;
        Ok(())
    }
}
