//! Transport processes are explicitly supplied by the owner. Never invoke a local shell.
use anyhow::{ensure, Context, Result};
use std::{ffi::OsString, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::BufReader,
    process::Command,
    time::{sleep, timeout},
};
use wx_db::{
    archive::Identity,
    journal::{schema::now_unix_ms, types::OutboundPlan, Journal},
    transfer, Archive,
};

const IDLE_POLL_MS: u64 = 2_000;

fn idle_sleep(now_ms: i64, next_retry_at_ms: Option<i64>) -> Duration {
    let wait_ms = match next_retry_at_ms {
        Some(due) if due <= now_ms => 0,
        Some(due) => u64::try_from(due - now_ms)
            .unwrap_or(IDLE_POLL_MS)
            .min(IDLE_POLL_MS),
        None => IDLE_POLL_MS,
    };
    Duration::from_millis(wait_ms.max(1))
}

fn ensure_drained(j: &Journal, plan: &OutboundPlan) -> Result<()> {
    let rejected = j.unresolved_rejection_count()?;
    let coverage = j.rejected_coverage_count()?;
    ensure!(
        rejected == 0 && coverage == 0 && plan.failed_objects == 0 && plan.waiting_objects == 0,
        "{rejected} rejected fact(s), {coverage} rejected range(s) and {} failed staged object obligation(s) remain unconfirmed ({} waiting for retry); inspect producer status",
        plan.failed_objects,
        plan.waiting_objects
    );
    Ok(())
}

#[derive(clap::Args)]
pub struct Push {
    #[arg(long)]
    destination: String,
    #[arg(long)]
    incarnation: String,
    /// Keep polling the journal and retry failed rounds with bounded backoff.
    #[arg(long, conflicts_with = "once")]
    follow: bool,
    /// Run one bounded observation, coverage and media round instead of draining.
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
            let mut next_retry_at = None;
            loop {
                if connected {
                    // Sample before checking work so writes racing the check wake the next poll.
                    let version = j.capture_version()?;
                    let now = now_unix_ms();
                    if idle_at == Some(version) && next_retry_at.is_none_or(|due| now < due) {
                        sleep(idle_sleep(now, next_retry_at)).await;
                        continue;
                    }
                    let plan = j.outbound_plan_at(&expected.uid, &expected.incarnation, now)?;
                    if !plan.has_ready_work() {
                        if !self.follow {
                            return ensure_drained(j, &plan);
                        }
                        idle_at = Some(version);
                        next_retry_at = plan.next_retry_at_ms;
                        sleep(idle_sleep(now, next_retry_at)).await;
                        continue;
                    }
                    idle_at = None;
                    next_retry_at = None;
                }
                let result = timeout(Duration::from_secs(self.timeout), self.round(j, &expected))
                    .await
                    .context("delivery round timed out")
                    .and_then(|r| r);
                match result {
                    Ok(report) => {
                        connected = true;
                        delay = 1;
                        if report.rejected_facts > 0 {
                            eprintln!(
                                "Fact delivery quarantined {} permanently rejected observation(s); unrelated work continues",
                                report.rejected_facts
                            );
                        }
                        if report.rejected_coverage > 0 {
                            eprintln!("Range declaration refused; inspect producer coverage --rejections");
                        }
                        if report.failed_objects > 0 {
                            eprintln!(
                                "Media delivery deferred for {} obligation(s); remaining work continues",
                                report.failed_objects
                            );
                        }
                        if !self.follow || !report.idle() {
                            super::output(&report)?;
                        }
                        if self.once {
                            ensure!(
                                report.rejected_facts == 0 && report.rejected_coverage == 0 && report.failed_objects == 0,
                                "delivery round left {} rejected fact(s), {} rejected range(s) and {} failed staged object obligation(s) unconfirmed",
                                report.rejected_facts,
                                report.rejected_coverage,
                                report.failed_objects
                            );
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
        let status = child.wait().await?;
        if report.failed_objects == 0 {
            ensure!(status.success(), "transport did not finish cleanly");
        }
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
                .context("start owner or serve --delivery first")?;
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
