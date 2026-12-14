//! Opt-in full verification of one externally pinned strict drill. The cached
//! observation dies with this process; a restart must read the bytes again.
use super::monitor::{Job, Monitor};
use anyhow::Result;
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use wx_db::{archive::ArchiveReader, journal::schema::now_unix_ms, protection::EvidenceState};

pub struct Config {
    pub repo: PathBuf,
    pub identity: PathBuf,
    pub drill: String,
    pub point: String,
    pub interval: Duration,
}

#[derive(Clone, Default)]
pub struct Observation {
    state: Option<&'static str>,
    checked_ms: Option<i64>,
    expires_ms: Option<i64>,
    deadline: Option<Instant>,
    cut: Option<i64>,
    originals: Option<u64>,
}
impl Observation {
    pub fn initial(enabled: bool) -> Self {
        Self {
            state: enabled.then_some("starting"),
            ..Self::default()
        }
    }
    pub fn unavailable() -> Self {
        Self {
            state: Some("unverified"),
            ..Self::default()
        }
    }
    pub fn snapshot(&self) -> Value {
        let now = now_unix_ms();
        let state = match self.state {
            Some("verified") if self.checked_ms.is_some_and(|t| now < t) => "clock_error",
            Some("verified" | "unverified" | "waiting" | "checking")
                if self.expires_ms.is_some_and(|t| now >= t) =>
            {
                "expired"
            }
            Some("verified") if self.deadline.is_none_or(|t| Instant::now() >= t) => "stale",
            Some(s) => s,
            None => "disabled",
        };
        json!({"state":state, "last_verified_ms":self.checked_ms,"expires_ms":self.expires_ms,
            "last_verified_cut":self.cut,"last_verified_originals":self.originals,
            "independent_domain_verified":false,"authorizes_reclamation":false})
    }
}

enum Outcome {
    Verified {
        cut: i64,
        originals: u64,
        expires: i64,
    },
    Stop(&'static str),
}

fn check(
    reader: &ArchiveReader,
    config: &Config,
    monitor: Monitor,
    stop: watch::Receiver<crate::web::Notice>,
) -> Result<Outcome> {
    let evidence = reader.archive().drill_status(&config.drill)?;
    let reason = match evidence.state {
        EvidenceState::Current => None,
        EvidenceState::Historical => Some("historical"),
        EvidenceState::Expired => Some("expired"),
        EvidenceState::ClockError => Some("clock_error"),
        EvidenceState::Revoked => Some("revoked"),
    };
    if let Some(reason) = reason {
        return Ok(Outcome::Stop(reason));
    }
    if evidence.drill.point.point != config.point {
        return Ok(Outcome::Stop("wrong_point"));
    }
    let r = reader.recheck_drill_with_progress(
        &config.drill,
        &config.repo,
        &config.point,
        &config.identity,
        move || {
            monitor.progress(Job::Recheck);
            !stop.borrow().stop
                && (evidence.drill.completed_ms..evidence.drill.expires_ms).contains(&now_unix_ms())
        },
    );
    if now_unix_ms() >= evidence.drill.expires_ms {
        return Ok(Outcome::Stop("expired"));
    }
    if now_unix_ms() < evidence.drill.completed_ms {
        return Ok(Outcome::Stop("clock_error"));
    }
    let r = r?;
    Ok(Outcome::Verified {
        cut: r.cut,
        originals: r.verified_objects,
        expires: evidence.drill.expires_ms,
    })
}

pub async fn run(
    reader: ArchiveReader,
    config: Config,
    monitor: Monitor,
    state: watch::Sender<Observation>,
    shutdown: watch::Receiver<crate::web::Notice>,
    repository_lane: std::sync::Arc<tokio::sync::Mutex<()>>,
) {
    let config = std::sync::Arc::new(config);
    let reader = std::sync::Arc::new(tokio::sync::Mutex::new(reader));
    // A failed full walk can be as expensive as a successful one. Back off
    // relative to the requested cadence; do not rescan terabytes every second.
    let floor = (config.interval / 8).clamp(Duration::from_secs(1), Duration::from_secs(300));
    let ceiling = config
        .interval
        .clamp(Duration::from_secs(30), Duration::from_secs(3600));
    let mut retry = floor;
    loop {
        monitor.waiting(Job::Recheck);
        state.send_modify(|s| s.state = Some("waiting"));
        let permit = repository_lane.clone().lock_owned().await;
        monitor.start(Job::Recheck);
        state.send_modify(|s| s.state = Some("checking"));
        let job = reader.clone();
        let spec = config.clone();
        let signals = monitor.clone();
        let stop = shutdown.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let current = job.blocking_lock().archive().reader()?;
            check(&current, &spec, signals, stop)
        })
        .await;
        let delay = match result {
            Ok(Ok(Outcome::Verified {
                cut,
                originals,
                expires,
            })) => {
                let now = now_unix_ms();
                if now >= expires {
                    state.send_modify(|s| s.state = Some("expired"));
                    monitor.problem(Job::Recheck, "expired", None);
                    return;
                }
                let delay = config
                    .interval
                    .min(Duration::from_millis((expires - now) as u64));
                state.send_replace(Observation {
                    state: Some("verified"),
                    checked_ms: Some(now),
                    expires_ms: Some(expires),
                    deadline: Some(Instant::now() + delay),
                    cut: Some(cut),
                    originals: Some(originals),
                });
                monitor.success(Job::Recheck, true);
                retry = floor;
                delay
            }
            Ok(Ok(Outcome::Stop(reason))) => {
                state.send_modify(|s| s.state = Some(reason));
                monitor.problem(Job::Recheck, reason, None);
                return;
            }
            _ => {
                // An outage or a busy repository is not proof of damage. Remove
                // the positive result immediately but preserve historical cuts.
                state.send_modify(|s| s.state = Some("unverified"));
                let delay = retry;
                monitor.problem(Job::Recheck, "unverified", Some(delay));
                retry = (retry * 2).min(ceiling);
                delay
            }
        };
        tokio::time::sleep(delay).await;
    }
}
