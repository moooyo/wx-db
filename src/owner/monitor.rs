//! Process-local progress signals. Reading this table never waits for a writer,
//! opens a database, takes the publication lock or touches a repository.
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use wx_db::journal::schema::now_unix_ms;

#[derive(Clone, Copy)]
pub(crate) enum Job {
    Writer,
    Projection,
    Inbox,
    Scrub,
    Protection,
    Recheck,
}
const NAMES: [&str; 6] = [
    "writer",
    "projection",
    "inbox",
    "scrub",
    "protection",
    "recheck",
];

#[derive(Clone, Default)]
struct Slot {
    // A retry is not progress. Keep the first outstanding time even if new
    // work keeps arriving, and refresh the stall deadline only on advancement.
    pending: Option<Instant>,
    advanced: Option<Instant>,
    attempt_ms: Option<i64>,
    success_ms: Option<i64>,
    progress_ms: Option<i64>,
    next: Option<Instant>,
    failures: u64,
    cause: Option<&'static str>,
    phase: Option<&'static str>,
    target: Option<i64>,
    watermark: Option<i64>,
    alerted: Option<&'static str>,
}
impl Slot {
    fn begin(&mut self, now: Instant) {
        self.pending.get_or_insert(now);
        self.phase = Some("running");
        self.attempt_ms = Some(now_unix_ms());
        self.next = None;
    }
    fn progress(&mut self, now: Instant) {
        self.progress_ms = Some(now_unix_ms());
        self.advanced = Some(now);
    }
    fn finish(&mut self, phase: &'static str, cause: Option<&'static str>) {
        self.pending = None;
        self.next = None;
        self.phase = Some(phase);
        self.cause = cause;
        if cause.is_some() {
            self.failures = self.failures.saturating_add(1);
        } else {
            self.success_ms = Some(now_unix_ms());
            self.failures = 0;
        }
    }
    fn deadline(&self, limit: Duration) -> Option<Instant> {
        let pending = self.pending?;
        Some(self.advanced.unwrap_or(pending).max(pending) + limit)
    }
    fn state(&self, now: Instant, limit: Duration) -> &'static str {
        if self.deadline(limit).is_some_and(|d| now >= d) {
            "stalled"
        } else {
            self.phase.unwrap_or("disabled")
        }
    }
}

#[derive(Clone)]
pub(crate) struct Monitor {
    slots: Arc<Mutex<[Slot; 6]>>,
    wake: Arc<Notify>,
    limit: Duration,
}
impl Monitor {
    pub fn new(limit: Duration) -> Self {
        Self {
            slots: Default::default(),
            wake: Default::default(),
            limit,
        }
    }
    fn update(&self, job: Job, f: impl FnOnce(&mut Slot, Instant)) {
        {
            let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
            let slot = &mut slots[job as usize];
            let old = (slot.deadline(self.limit), slot.cause, slot.phase);
            f(slot, Instant::now());
            if old == (slot.deadline(self.limit), slot.cause, slot.phase) {
                return;
            }
        }
        self.wake.notify_one();
    }
    pub fn enable(&self, job: Job) {
        self.update(job, |s, _| {
            s.phase = Some("idle");
            s.pending = None;
            s.next = None;
            s.cause = None;
            s.failures = 0;
        });
    }
    pub fn waiting(&self, job: Job) {
        self.update(job, |s, now| {
            s.pending.get_or_insert(now);
            s.phase = Some("waiting");
            s.next = None;
        });
    }
    pub fn start(&self, job: Job) {
        self.update(job, |s, now| s.begin(now));
    }
    pub fn progress(&self, job: Job) {
        // Never wake a timer once per object. Its existing deadline will be
        // reconsidered against the latest progress timestamp when it fires.
        let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        let slot = &mut slots[job as usize];
        let now = Instant::now();
        if slot
            .advanced
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_millis(100))
        {
            slot.progress(now);
            if slot.alerted == Some("stalled") {
                self.wake.notify_one();
            }
        }
    }
    pub fn success(&self, job: Job, advanced: bool) {
        self.update(job, |s, now| {
            if advanced {
                s.progress(now);
            }
            s.finish("idle", None);
        });
    }
    pub fn problem(&self, job: Job, cause: &'static str, retry: Option<Duration>) {
        self.update(job, |s, now| {
            if let Some(after) = retry {
                s.pending.get_or_insert(now);
                s.phase = Some("retrying");
                s.next = Some(now + after);
                s.failures = s.failures.saturating_add(1);
                s.cause = Some(cause);
            } else {
                s.finish("blocked", Some(cause));
            }
        });
    }
    // Administrative reads, WAL sampling and failed writes must not move the
    // last successful intake time or clear an alert about a refused write.
    pub fn writer_done(&self, outcome: Option<Result<bool, &'static str>>) {
        self.update(Job::Writer, |s, now| match outcome {
            Some(Ok(advanced)) => {
                if advanced {
                    s.progress(now);
                }
                s.finish("idle", None);
            }
            Some(Err(cause)) => s.finish("degraded", Some(cause)),
            None => {
                s.pending = None;
                s.phase = Some(if s.cause.is_some() {
                    "degraded"
                } else {
                    "idle"
                });
            }
        });
    }
    pub fn target(&self, head: i64) {
        self.update(Job::Projection, |s, now| {
            if s.phase.is_none() {
                return;
            }
            s.target = Some(head);
            if s.phase != Some("blocked")
                && s.watermark.is_none_or(|n| n < head)
                && s.pending.is_none()
            {
                s.begin(now);
            }
        });
    }
    pub fn published(&self, cut: i64) {
        self.update(Job::Projection, |s, now| {
            if s.watermark.is_none_or(|n| n < cut) {
                s.progress(now);
            }
            s.watermark = Some(cut);
            if s.target.is_none_or(|n| cut >= n) {
                if s.pending.is_some() || s.cause.is_some() {
                    s.finish("idle", None);
                }
            } else {
                s.pending.get_or_insert(now);
                s.phase = Some("running");
                s.next = None;
                s.cause = None;
                s.failures = 0;
            }
        });
    }
    pub fn snapshot(&self) -> Value {
        let slots = self.slots.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let now = Instant::now();
        let mut out = json!({"stall_after_ms":self.limit.as_millis()});
        for (name, s) in NAMES.iter().zip(slots.iter()) {
            out[*name] = json!({
                "state":s.state(now,self.limit), "cause":s.cause,
                "pending_ms":s.pending.map(|t|now.saturating_duration_since(t).as_millis()),
                "last_attempt_ms":s.attempt_ms,"last_success_ms":s.success_ms,"last_progress_ms":s.progress_ms,
                "consecutive_failures":s.failures,"retry_in_ms":s.next.map(|t|t.saturating_duration_since(now).as_millis()),
                "watermark":s.watermark,"target":s.target,
            });
        }
        out
    }
    // Wake on transitions and deadlines only. No periodic healthy tick or event log.
    pub async fn alerts(self) {
        loop {
            let mut changes = Vec::new();
            let mut due = None;
            {
                let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
                let now = Instant::now();
                for (name, s) in NAMES.iter().zip(slots.iter_mut()) {
                    let stalled = s.state(now, self.limit) == "stalled";
                    if !stalled {
                        if let Some(d) = s.deadline(self.limit) {
                            due = Some(due.map_or(d, |prev: Instant| prev.min(d)));
                        }
                    }
                    let alert = if stalled { Some("stalled") } else { s.cause };
                    if s.alerted != alert {
                        changes.push((*name, alert.unwrap_or("recovered")));
                        s.alerted = alert;
                    }
                }
            }
            for (name, state) in changes {
                eprintln!("Owner component {name}: {state}");
            }
            match due {
                Some(t) => {
                    let _ = tokio::time::timeout_at(t.into(), self.wake.notified()).await;
                }
                None => self.wake.notified().await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_does_not_mask_a_failed_write() {
        let m = Monitor::new(Duration::from_secs(30));
        m.start(Job::Writer);
        m.writer_done(Some(Err("storage")));
        m.start(Job::Writer);
        m.writer_done(None);
        let state = m.snapshot();
        assert_eq!(state["writer"]["state"], "degraded");
        assert!(state["writer"]["last_success_ms"].is_null());
        m.start(Job::Writer);
        m.writer_done(Some(Ok(true)));
        assert_eq!(m.snapshot()["writer"]["state"], "idle");
    }

    #[test]
    fn retries_and_more_input_do_not_fake_progress() {
        let m = Monitor::new(Duration::from_secs(10));
        m.target(4);
        assert_eq!(m.snapshot()["projection"]["state"], "disabled");
        m.enable(Job::Projection);
        m.target(4);
        m.published(2);
        m.update(Job::Projection, |s, now| {
            s.pending = Some(now - Duration::from_secs(30));
            s.advanced = Some(now - Duration::from_secs(11));
        });
        m.target(7);
        m.problem(Job::Projection, "catalog", Some(Duration::from_secs(1)));
        m.start(Job::Projection);
        assert_eq!(m.snapshot()["projection"]["state"], "stalled");
        m.published(6);
        assert_eq!(m.snapshot()["projection"]["state"], "running");
        m.published(7);
        m.target(7);
        let s = m.snapshot();
        assert_eq!(s["projection"]["state"], "idle");
        assert_eq!(s["projection"]["consecutive_failures"], 0);
        assert!(s["projection"]["pending_ms"].is_null());
    }
}
