//! A private, path-free maintenance trigger. Both repository and identity are
//! chosen by the owner at startup, not by a browser, inbox or client request.
use crate::owner::monitor::{Job, Monitor};
use anyhow::{ensure, Context, Result};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    task::JoinHandle,
    time::timeout,
};
use wx_db::{
    protection::{Profile, Report},
    Archive,
};

mod history;
use history::History;
use tokio::sync::watch;

#[derive(Clone, Copy, serde::Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Disabled,
    Listening,
    Running,
    Succeeded,
    Failed,
    Unavailable,
}

/// Listener availability and the last job outcome are independent. Success
/// only describes this archive's historical job, never current repo health.
#[derive(Clone, Default, serde::Serialize)]
pub struct Status {
    pub state: State,
    listening: bool,
    listener_failures: u64,
    retry_in_ms: Option<u64>,
    history: Option<History>,
    history_error: bool,
}
impl Status {
    pub fn load(a: &Archive, root: &Path) -> Self {
        let history = History::load(root, a);
        Self {
            history_error: history.is_err(),
            history: history.unwrap_or_default(),
            ..Self::default()
        }
    }
    pub fn strict_lag(&self, head: i64, objects: i64) -> Option<serde_json::Value> {
        self.history.as_ref()?.strict_lag(head, objects)
    }

    fn connected(&mut self) {
        self.listening = true;
        self.retry_in_ms = None;
        self.state = if self.history_error || self.history.as_ref().is_some_and(History::failed) {
            State::Failed
        } else {
            State::Listening
        };
    }
}

pub type Settings = (PathBuf, (PathBuf, PathBuf));
const START: &[u8; 10] = b"protect-1\n";

const SALVAGE: &[u8; 10] = b"salvage-1\n";

pub fn trigger(root: &Path, profile: Profile) -> Result<Report> {
    let mut client = UnixStream::connect(root.join("protect.sock"))
        .context("start owner or serve with protection configured")?;
    client.write_all(match profile {
        Profile::Strict => START,
        Profile::Salvage => SALVAGE,
    })?;
    let mut result = Vec::new();
    client.take(16385).read_to_end(&mut result)?;
    ensure!(result.len() <= 16384, "oversized response");
    let reply: Result<Report, String> = serde_json::from_slice(&result)?;
    let report = reply.map_err(anyhow::Error::msg)?;
    ensure!(
        report.profile == profile && report.complete == (profile == Profile::Strict),
        "wrong protection profile"
    );
    Ok(report)
}

fn execute(
    owner: &wx_db::archive::ArchiveReader,
    settings: Settings,
    profile: Profile,
    status: watch::Sender<Status>,
    monitor: Monitor,
) -> Result<Report> {
    let (root, (repo, identity)) = settings;
    let a = owner.archive();
    let prior = status.borrow().history.clone();
    let mut state = History::start(a, profile, prior);
    // Never replace an unreadable or foreign history file. A telemetry fault
    // must not prevent a real backup or imply it succeeded. On crash the
    // persisted start is an unknown outcome, not evidence of publication.
    let writable = History::load(&root, a).is_ok();
    let saved = writable && state.persist(&root, a).is_ok();
    status.send_modify(|s| {
        s.history = Some(state.clone());
        s.history_error = !saved;
        s.state = State::Running;
    });
    let result = owner.archive().reader().and_then(|current| {
        current.protect_with_progress(&repo, &identity, profile, move || {
            monitor.progress(Job::Protection)
        })
    });
    state.finish(&result);
    let saved = writable && state.persist(&root, a).is_ok();
    status.send_modify(|s| {
        s.history = Some(state);
        s.history_error = !saved;
        s.state = if result.is_ok() {
            State::Succeeded
        } else {
            State::Failed
        };
    });
    result
}

pub fn listen(
    a: &Archive,
    settings: Settings,
    status: watch::Sender<Status>,
    retry: bool,
    monitor: Monitor,
    repository_lane: std::sync::Arc<tokio::sync::Mutex<()>>,
) -> Result<JoinHandle<()>> {
    let reader = std::sync::Arc::new(tokio::sync::Mutex::new(a.reader()?));
    let path = settings.0.join("protect.sock");
    let mut socket = match crate::owner::Socket::bind(path.clone()) {
        Ok(socket) => {
            status.send_modify(Status::connected);
            Some(socket)
        }
        Err(_) if retry => None,
        Err(e) => return Err(e),
    };
    if matches!(status.borrow().state, State::Failed) {
        monitor.problem(Job::Protection, "prior_failure", None);
    }
    Ok(tokio::spawn(async move {
        let mut delay = 500;
        loop {
            let Some(active) = socket.as_ref() else {
                monitor.problem(
                    Job::Protection,
                    "listener_unavailable",
                    Some(Duration::from_millis(delay)),
                );
                status.send_modify(|s| {
                    s.state = State::Unavailable;
                    s.listening = false;
                    s.listener_failures = s.listener_failures.saturating_add(1);
                    s.retry_in_ms = Some(delay);
                });
                tokio::time::sleep(Duration::from_millis(delay)).await;
                delay = (delay * 2).min(30_000);
                socket = crate::owner::Socket::bind(path.clone()).ok();
                if socket.is_some() {
                    status.send_modify(Status::connected);
                    if matches!(status.borrow().state, State::Failed) {
                        monitor.problem(Job::Protection, "prior_failure", None);
                    } else {
                        monitor.enable(Job::Protection);
                    }
                }
                continue;
            };
            let Ok((mut stream, _)) = active.listener.accept().await else {
                socket = None;
                continue;
            };
            delay = 500;
            let mut request = [0u8; START.len()];
            if !matches!(
                timeout(Duration::from_secs(5), stream.read_exact(&mut request)).await,
                Ok(Ok(_))
            ) {
                continue;
            }
            let profile = if request == *START {
                Profile::Strict
            } else if request == *SALVAGE {
                Profile::Salvage
            } else {
                continue;
            };
            // One job at a time. A blocking job retains the ownership fence
            // through publication and final telemetry even during shutdown.
            monitor.waiting(Job::Protection);
            let permit = repository_lane.clone().lock_owned().await;
            monitor.start(Job::Protection);
            let paths = settings.clone();
            let updates = status.clone();
            let progress = monitor.clone();
            let reader = reader.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let owner = reader.blocking_lock();
                execute(&owner, paths, profile, updates, progress)
            })
            .await
            .unwrap_or_else(|_| {
                status.send_modify(|s| {
                    s.state = State::Failed;
                    if let Some(h) = s.history.as_mut() {
                        h.interrupted();
                    }
                });
                Err(anyhow::anyhow!("protection job interrupted"))
            });
            if result.is_err() {
                monitor.problem(Job::Protection, "backup_failed", None);
            } else if status.borrow().history_error {
                monitor.problem(Job::Protection, "telemetry_failed", None);
            } else {
                monitor.success(Job::Protection, true);
            }
            let reply = result.map_err(|err| format!("{err:#}"));
            if let Ok(raw) = serde_json::to_vec(&reply) {
                let _ = timeout(Duration::from_secs(5), stream.write_all(&raw)).await;
            }
        }
    }))
}
