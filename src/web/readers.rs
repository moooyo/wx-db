//! Bounded request leases. Only opening a matched snapshot touches the
//! projection guard; queries, hydration and file opens run after unlocking it.
use super::{Arc, Duration, Instant, Mutex, Result, Shared, StatusCode, View};
use serde::{Serialize, Serializer};
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use wx_db::{
    archive::ArchiveReader, catalog::ReadLimit, contacts::Names, search::SearchReader, Catalog,
};

const LIMIT: usize = 4;
const DEADLINE: Duration = Duration::from_secs(15);
const REPORT_DEADLINE: Duration = Duration::from_secs(45);

/// Content-free telemetry. Do not expose global counters in a room view.
#[derive(Clone, Default)]
pub(super) struct Readers(Arc<Counters>);
#[derive(Default)]
struct Counters {
    slots: Mutex<[Option<Instant>; LIMIT]>,
    refused: AtomicU64,
    expired: AtomicU64,
    cancelled: AtomicU64,
    completed: AtomicU64,
}

impl Serialize for Readers {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let slots = self
            .0
            .slots
            .lock()
            .map_err(|_| serde::ser::Error::custom("reader state unavailable"))?;
        json!({"limit":LIMIT,"active":slots.iter().flatten().count(),"coverage_active":slots[0].is_some(),
            "oldest_ms":slots.iter().flatten().min().map(|start|start.elapsed().as_millis() as u64),
            "refused":self.0.refused.load(Ordering::Relaxed),"expired":self.0.expired.load(Ordering::Relaxed),
            "cancelled":self.0.cancelled.load(Ordering::Relaxed),"completed":self.0.completed.load(Ordering::Relaxed)
        }).serialize(serializer)
    }
}

struct Permit {
    pool: Readers,
    slot: usize,
}
impl Drop for Permit {
    fn drop(&mut self) {
        if let Ok(mut slots) = self.pool.0.slots.lock() {
            slots[self.slot] = None;
        }
    }
}

/// Dropping an HTTP handler cancels the work, not its permit. The blocking
/// worker keeps the permit until its transaction and query have really ended.
struct Cancel {
    pool: Readers,
    limit: ReadLimit,
    armed: bool,
}
impl Drop for Cancel {
    fn drop(&mut self) {
        if self.armed {
            self.limit.cancel();
            self.pool.0.cancelled.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Readers {
    fn acquire(&self, coverage: bool) -> Option<Permit> {
        let mut slots = self.0.slots.lock().ok()?;
        let mut range = if coverage { 0..1 } else { 1..LIMIT };
        if let Some(slot) = range.find(|&i| slots[i].is_none()) {
            slots[slot] = Some(Instant::now());
            return Some(Permit {
                pool: self.clone(),
                slot,
            });
        }
        self.0.refused.fetch_add(1, Ordering::Relaxed);
        None
    }
}

pub(super) struct Snapshot {
    head: i64,
    pub room: Option<String>,
    pub reader: ArchiveReader,
    pub catalog: Catalog,
    pub index: Option<SearchReader>,
    pub names: Option<Arc<Names>>,
}
impl Snapshot {
    fn open(v: &View, limit: ReadLimit) -> Result<Self> {
        let reader = v.reader.limited(&limit)?;
        let catalog = v.catalog.read_snapshot(&reader, limit)?;
        anyhow::ensure!(catalog.consumed()? == v.head, "inconsistent projection cut");
        Ok(Self {
            head: v.head,
            room: v.room.clone(),
            reader,
            catalog,
            index: v.index.as_ref().map(|s| s.snapshot()),
            names: v.names.clone(),
        })
    }
    pub fn allows(&self, room: &str) -> bool {
        self.room.as_ref().is_none_or(|r| r == room)
    }
    pub fn require_handle(&self, handle: &str) -> Result<()> {
        anyhow::ensure!(
            self.allows(&self.catalog.get(handle)?.message.room),
            "not available"
        );
        Ok(())
    }
}

// Do not leave detached tasks waiting forever behind a busy publisher after
// the HTTP request has gone away. Uncontended reads take the fast path.
pub(super) fn guard<'a>(
    state: &'a Shared,
    limit: &ReadLimit,
) -> std::result::Result<std::sync::MutexGuard<'a, View>, StatusCode> {
    let mut delay = Duration::from_millis(1);
    loop {
        if limit.expired() {
            return Err(StatusCode::GATEWAY_TIMEOUT);
        }
        match state.view.try_lock() {
            Ok(view) => return Ok(view),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return Err(StatusCode::SERVICE_UNAVAILABLE)
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::park_timeout(delay);
                delay = (delay * 2).min(Duration::from_millis(25));
            }
        }
    }
}

pub(super) async fn execute<T: Send + 'static>(
    state: Shared,
    coverage: bool,
    op: impl FnOnce(&Snapshot) -> Result<T> + Send + 'static,
) -> std::result::Result<Result<T>, StatusCode> {
    let ttl = if coverage { REPORT_DEADLINE } else { DEADLINE };
    bounded(state, coverage, ttl, op).await
}

async fn bounded<T: Send + 'static>(
    state: Shared,
    coverage: bool,
    ttl: Duration,
    op: impl FnOnce(&Snapshot) -> Result<T> + Send + 'static,
) -> std::result::Result<Result<T>, StatusCode> {
    let pool = state.readers.clone();
    let permit = pool
        .acquire(coverage)
        .ok_or(StatusCode::TOO_MANY_REQUESTS)?;
    let deadline = Instant::now() + ttl;
    let limit = ReadLimit::until(deadline);
    let mut cancel = Cancel {
        pool: pool.clone(),
        limit: limit.clone(),
        armed: true,
    };
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let snapshot = {
            let view = guard(&state, &limit)?;
            if !view.catalog_ready {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Snapshot::open(&view, limit.clone()).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        };
        if limit.expired() {
            return Err(StatusCode::GATEWAY_TIMEOUT);
        }
        let result = op(&snapshot);
        // A move, recall or epoch switch while a restricted read was running
        // invalidates that response. Never keep the SQLite pin while waiting.
        let restricted = snapshot.room.is_some();
        let cut = snapshot.head;
        let epoch = snapshot.catalog.epoch.clone();
        drop(snapshot);
        if restricted {
            let view = guard(&state, &limit)?;
            if !view.catalog_ready || view.head != cut || view.catalog.epoch != epoch {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
        }
        Ok(result)
    });
    let result = tokio::time::timeout_at(deadline.into(), worker).await;
    cancel.armed = false;
    if result.is_err() || cancel.limit.expired() {
        cancel.limit.cancel();
        pool.0.expired.fetch_add(1, Ordering::Relaxed);
        return Err(StatusCode::GATEWAY_TIMEOUT);
    }
    match result {
        Ok(Ok(outcome)) => {
            pool.0.completed.fetch_add(1, Ordering::Relaxed);
            outcome
        }
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use tokio::sync::oneshot;
    use wx_db::{
        search::{Filter, Search},
        Archive,
    };

    fn fact(id: &str, room: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({"account":"lab","producer":"fixture","generation":"g","uid":id,"record":id,
            "stream":"message","observed":1,"version":1,"payload":{"room":room,"sender":"person","time":1,"order":1,"text":"needle"}})).unwrap()
    }
    fn query() -> Filter {
        Filter {
            text: "needle".into(),
            ..Default::default()
        }
    }
    fn readers(state: &Shared) -> serde_json::Value {
        serde_json::to_value(&state.readers).unwrap()
    }

    #[tokio::test]
    async fn pinned_query_survives_projection_commit_and_epoch_switch_without_blocking(
    ) -> Result<()> {
        let t = tempfile::tempdir()?;
        let mut a = Archive::init(t.path(), "lab")?;
        a.append(&[fact("1", "old")])?;
        let (state, _, _) = super::super::open(&a, None)?;
        let (started, ready) = oneshot::channel();
        let (release, go) = mpsc::channel();
        let held = tokio::spawn(execute(state.clone(), false, move |old| {
            let _ = started.send(());
            go.recv_timeout(Duration::from_secs(10))?;
            let page = old.index.as_ref().unwrap().run(&old.catalog, &query())?;
            assert_eq!(old.catalog.timeline("new", 50)?.len(), 0);
            Ok(page)
        }));
        ready.await?;
        assert_eq!(readers(&state)["active"], 1);
        a.append(&[fact("2", "new")])?;
        let original_epoch = {
            let mut view = state
                .view
                .try_lock()
                .expect("query holds the projection guard");
            let v = &mut *view;
            v.catalog.advance(&a)?;
            v.index.as_mut().unwrap().sync(&v.catalog)?;
            v.head = v.catalog.consumed()?;
            v.catalog.epoch.clone()
        };
        let page = execute(state.clone(), false, |s| {
            s.index.as_ref().unwrap().run(&s.catalog, &query())
        })
        .await
        .unwrap()?;
        assert_eq!((page.archive_cut, page.total), (2, 2));
        assert_eq!(page.facets["new"], 1);
        {
            let mut v = state.view.lock().unwrap();
            v.catalog = Catalog::rebuild(&a)?;
            v.index = Some(Search::open(&a, &v.catalog)?);
            assert_ne!(v.catalog.epoch, original_epoch);
        }
        release.send(())?;
        let old = held.await?.unwrap()?;
        assert_eq!((old.archive_cut, old.total), (1, 1));
        assert_eq!(old.epoch, original_epoch);
        assert_eq!(old.facets.len(), 1);
        assert_eq!(readers(&state)["active"], 0);
        Ok(())
    }

    #[tokio::test]
    async fn saturated_coverage_and_cancelled_work_cannot_consume_the_interactive_lane(
    ) -> Result<()> {
        let t = tempfile::tempdir()?;
        let a = Archive::init(t.path(), "lab")?;
        let (state, _, _) = super::super::open(&a, None)?;
        let (entered, ready) = oneshot::channel();
        let (release, go) = mpsc::channel();
        let (done, finished) = oneshot::channel();
        let task = tokio::spawn(execute(state.clone(), true, move |s| {
            let _ = entered.send(());
            go.recv_timeout(Duration::from_secs(5))?;
            let _ = done.send(s.index.as_ref().unwrap().run(&s.catalog, &query()).is_err());
            Ok(())
        }));
        ready.await?;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(readers(&state)["cancelled"], 1);
        assert_eq!(
            execute(state.clone(), true, |_| Ok(())).await.unwrap_err(),
            StatusCode::TOO_MANY_REQUESTS
        );
        execute(state.clone(), false, |_| Ok(())).await.unwrap()?;
        release.send(())?;
        assert!(finished.await?);
        let deadline = Instant::now() + Duration::from_secs(2);
        while readers(&state)["active"] != 0 {
            assert!(Instant::now() < deadline);
            tokio::task::yield_now().await;
        }
        execute(state.clone(), true, |_| Ok(())).await.unwrap()?;
        let slots: Vec<_> = (1..LIMIT)
            .map(|_| state.readers.acquire(false).unwrap())
            .collect();
        assert_eq!(
            execute(state.clone(), false, |_| Ok(())).await.unwrap_err(),
            StatusCode::TOO_MANY_REQUESTS
        );
        drop(slots);
        assert_eq!(readers(&state)["refused"], 2);
        Ok(())
    }

    #[tokio::test]
    async fn deadline_is_not_a_partial_result_or_early_release() -> Result<()> {
        let t = tempfile::tempdir()?;
        let a = Archive::init(t.path(), "lab")?;
        let (state, _, _) = super::super::open(&a, None)?;
        let (entered, ready) = oneshot::channel();
        let (release, go) = mpsc::channel();
        let task = tokio::spawn(bounded(
            state.clone(),
            true,
            Duration::from_millis(300),
            move |_| {
                let _ = entered.send(());
                go.recv_timeout(Duration::from_secs(5))?;
                Ok(42)
            },
        ));
        ready.await?;
        assert_eq!(task.await?.unwrap_err(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(readers(&state)["expired"], 1);
        assert_eq!(readers(&state)["active"], 1);
        release.send(())?;
        Ok(())
    }
    #[tokio::test]
    async fn scoped_response_does_not_cross_a_concurrent_publication() -> Result<()> {
        let t = tempfile::tempdir()?;
        let mut a = Archive::init(t.path(), "lab")?;
        a.append(&[fact("first", "r")])?;
        let (state, _, _) = super::super::open(&a, Some("r".into()))?;
        let (entered, ready) = oneshot::channel();
        let (release, go) = mpsc::channel();
        let task = tokio::spawn(execute(state.clone(), false, move |v| {
            let value = v.catalog.timeline("r", 10)?;
            let _ = entered.send(());
            go.recv_timeout(Duration::from_secs(5))?;
            Ok(value.len())
        }));
        ready.await?;
        a.append(&[fact("second", "r")])?;
        {
            let mut view = state.view.try_lock().unwrap();
            view.catalog.advance(&a)?;
            view.head = view.catalog.consumed()?;
        }
        release.send(())?;
        assert_eq!(task.await?.unwrap_err(), StatusCode::SERVICE_UNAVAILABLE);
        Ok(())
    }
}
