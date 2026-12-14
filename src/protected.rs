//! A private, path-free maintenance trigger. Both repository and identity are
//! chosen by the owner at startup, not by a browser, inbox or client request.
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

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Disabled,
    Ready,
    Running,
    Succeeded,
    Failed,
    Unavailable,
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

pub fn listen(
    a: &Archive,
    (root, (repo, identity)): Settings,
    status: tokio::sync::watch::Sender<State>,
) -> Result<JoinHandle<()>> {
    let reader = a.reader()?;
    let socket = crate::owner::Socket::bind(root.join("protect.sock"))?;
    // Exactly one job at a time. The reader owns a clone of the owner lock;
    // shutdown waits for any already-started blocking job before releasing it.
    status.send_replace(State::Ready);
    Ok(tokio::spawn(async move {
        let mut owner = reader;
        while let Ok((mut stream, _)) = socket.listener.accept().await {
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
            let (r, i) = (repo.clone(), identity.clone());
            status.send_replace(State::Running);
            let job = tokio::task::spawn_blocking(move || {
                let result = owner
                    .protect_as(&r, &i, profile)
                    .map_err(|err| format!("{err:#}"));
                (owner, result)
            });
            let Ok((reader, reply)) = job.await else {
                break;
            };
            status.send_replace(if reply.is_ok() {
                State::Succeeded
            } else {
                State::Failed
            });
            owner = reader;
            if let Ok(raw) = serde_json::to_vec(&reply) {
                let _ = timeout(Duration::from_secs(5), stream.write_all(&raw)).await;
            }
        }
        status.send_replace(State::Unavailable);
    }))
}
