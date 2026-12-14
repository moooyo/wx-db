//! A private, path-free maintenance trigger. Both repository and identity are
//! chosen by the owner at startup, not by a browser, inbox or client request.
use anyhow::{ensure, Context, Result};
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
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
    task::JoinHandle,
    time::timeout,
};
use wx_db::{
    protection::{Profile, Report},
    Archive,
};

pub type Settings = (PathBuf, (PathBuf, PathBuf));
const START: &[u8; 10] = b"protect-1\n";

const SALVAGE: &[u8; 10] = b"salvage-1\n";

pub fn trigger(root: &Path, profile: Profile) -> Result<Report> {
    let mut client = UnixStream::connect(root.join("protect.sock"))
        .context("start serve with protection configured")?;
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

struct Cleanup(PathBuf, u64);
impl Drop for Cleanup {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.0)
            .is_ok_and(|m| m.file_type().is_socket() && m.ino() == self.1)
        {
            let _ = fs::remove_file(&self.0);
        }
    }
}

pub fn listen(a: &Archive, (root, (repo, identity)): Settings) -> Result<JoinHandle<()>> {
    let reader = a.reader()?;
    let path = root.join("protect.sock");
    if let Ok(m) = fs::symlink_metadata(&path) {
        ensure!(m.file_type().is_socket(), "protection socket path occupied");
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let cleanup = Cleanup(path.clone(), fs::symlink_metadata(path)?.ino());
    // Exactly one job at a time. The reader owns a clone of the owner lock;
    // shutdown waits for any already-started blocking job before releasing it.
    Ok(tokio::spawn(async move {
        let _cleanup = cleanup;
        let mut owner = reader;
        while let Ok((mut stream, _)) = listener.accept().await {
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
            let job = tokio::task::spawn_blocking(move || {
                let result = owner
                    .protect_as(&r, &i, profile)
                    .map_err(|err| format!("{err:#}"));
                (owner, result)
            });
            let Ok((reader, reply)) = job.await else {
                return;
            };
            owner = reader;
            if let Ok(raw) = serde_json::to_vec(&reply) {
                let _ = timeout(Duration::from_secs(5), stream.write_all(&raw)).await;
            }
        }
    }))
}
