//! Transport processes are explicitly supplied by the owner. Never invoke a local shell.
use anyhow::{ensure, Context, Result};
use std::{ffi::OsString, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::BufReader,
    process::Command,
    time::{sleep, timeout},
};
use wx_db::{archive::Identity, journal::Journal, transfer, Archive};

#[derive(clap::Args)]
pub struct Push {
    #[arg(long)]
    destination: String,
    #[arg(long)]
    incarnation: String,
    /// Keep polling the journal and retry failed rounds with bounded backoff.
    #[arg(long, conflicts_with = "once")]
    follow: bool,
    /// Run only one batch and one object chunk instead of draining.
    #[arg(long)]
    once: bool,
    #[arg(long,default_value_t=120,value_parser=clap::value_parser!(u64).range(1..=3600))]
    timeout: u64,
    /// Trusted executable and arguments, e.g. -- ssh HOST wx-db --root ARCHIVE receive-stream
    #[arg(last=true,required=true,num_args=1..)]
    command: Vec<OsString>,
}
fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}
impl Push {
    pub fn run(self, j: &mut Journal) -> Result<()> {
        let _guard = j.sender_lock()?;
        let expected = Identity {
            account: j.account().into(),
            uid: self.destination.clone(),
            incarnation: self.incarnation.clone(),
        };
        runtime()?.block_on(async {
            let mut delay = 1;
            let mut connected = false;
            let mut idle_at = None;
            loop {
                if connected {
                    // Sample before checking work so writes racing the check wake the next poll.
                    let version = j.capture_version()?;
                    if idle_at == Some(version)
                        || !j.has_outbound_work(&expected.uid, &expected.incarnation)?
                    {
                        if !self.follow {
                            return Ok(());
                        }
                        idle_at = Some(version);
                        sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    idle_at = None;
                }
                let result = timeout(Duration::from_secs(self.timeout), self.round(j, &expected))
                    .await
                    .context("delivery round timed out")
                    .and_then(|r| r);
                match result {
                    Ok(report) => {
                        connected = true;
                        delay = 1;
                        if !self.follow || !report.idle() {
                            super::output(&report)?;
                        }
                        if self.once || (!self.follow && report.idle()) {
                            return Ok(());
                        }
                    }
                    Err(error) if self.follow => {
                        eprintln!("Delivery pending: {error:#}; retry in {delay}s");
                        sleep(Duration::from_secs(delay)).await;
                        delay = (delay * 2).min(60);
                    }
                    Err(error) => return Err(error),
                }
            }
        })
    }
    async fn round(&self, j: &mut Journal, expected: &Identity) -> Result<transfer::Progress> {
        let mut child = Command::new(&self.command[0])
            .args(&self.command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let input = BufReader::new(child.stdout.take().context("missing transport output")?);
        let out = child.stdin.take().context("missing transport input")?;
        let report = transfer::send(j, expected, input, out).await?;
        ensure!(
            child.wait().await?.success(),
            "transport did not finish cleanly"
        );
        Ok(report)
    }
}

// Explicit userspace copies prevent a blocking splice from holding the output
// pipe while waiting for the next request on the opposite half of the socket.
fn relay_bytes(
    mut input: impl std::io::Read,
    mut output: impl std::io::Write,
) -> std::io::Result<()> {
    let mut buf = [0; 65536];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        output.write_all(&buf[..n])?;
        output.flush()?;
    }
}

pub fn receive(root: &Path, live: bool) -> Result<()> {
    runtime()?.block_on(async {
        if live {
            // On a receiver error the sender is waiting for a reply, not closing
            // stdin. Do not let a blocking stdin read keep this relay alive.
            let mut socket = std::os::unix::net::UnixStream::connect(transfer::socket(root))
                .context("start serve --delivery first")?;
            let mut writer = socket.try_clone()?;
            std::thread::spawn(move || {
                let _ = relay_bytes(std::io::stdin().lock(), &mut writer);
                let _ = writer.shutdown(std::net::Shutdown::Write);
            });
            relay_bytes(&mut socket, std::io::stdout().lock())?;
        } else {
            let mut archive = Archive::open(root)?;
            transfer::receive(
                archive.identity().clone(),
                BufReader::new(tokio::io::stdin()),
                tokio::io::stdout(),
                |req| std::future::ready(transfer::apply(&mut archive, req)),
            )
            .await?;
        }
        Ok(())
    })
}
