//! Process-local admission for the running archive owner. These are conservative
//! scheduling estimates, not filesystem quotas or a substitute for write/fsync.
use crate::Archive;
use serde::Serialize;
use std::{
    collections::HashMap,
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, Mutex},
};

const MIB: u64 = 1024 * 1024;
pub const DEFAULT_RESERVE: u64 = 256 * MIB;
const RECOVERY_MARGIN: u64 = 32 * MIB;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Normal,
    Elevated,
    Pressure,
    Critical,
    Exhausted,
    Recovering,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Work {
    Facts,
    Media,
    Maintenance,
}
impl Work {
    fn margin(self) -> u64 {
        match self {
            Self::Facts => 0,
            Self::Media => 128 * MIB,
            Self::Maintenance => 256 * MIB,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub state: State,
    pub available_bytes: u64,
    pub reserve_bytes: u64,
    pub in_flight_bytes: u64,
    pub headroom_bytes: u64,
    pub facts_ready: bool,
    pub media_ready: bool,
    pub maintenance_ready: bool,
    pub refusals: u64,
    pub wal_bytes: u64,
}

#[derive(Default)]
struct Volume {
    held: u64,
    paused: [bool; 3],
    refusals: u64,
}
impl Volume {
    fn sample(&mut self, available: u64, reserve: u64) -> Status {
        let room = available.saturating_sub(reserve).saturating_sub(self.held);
        let mut recovering = false;
        for work in [Work::Facts, Work::Media, Work::Maintenance] {
            let paused = &mut self.paused[work as usize];
            if room <= work.margin() {
                *paused = true;
            } else if room >= work.margin() + RECOVERY_MARGIN {
                *paused = false;
            } else if *paused {
                recovering = true;
            }
        }
        let state = if room == 0 {
            State::Exhausted
        } else if recovering {
            State::Recovering
        } else if room <= Work::Media.margin() {
            State::Critical
        } else if room <= Work::Maintenance.margin() {
            State::Pressure
        } else if room <= 512 * MIB {
            State::Elevated
        } else {
            State::Normal
        };
        Status {
            state,
            available_bytes: available,
            reserve_bytes: reserve,
            in_flight_bytes: self.held,
            headroom_bytes: room,
            facts_ready: !self.paused[0],
            media_ready: !self.paused[1],
            maintenance_ready: !self.paused[2],
            refusals: self.refusals,
            wal_bytes: 0,
        }
    }
    fn admit(&mut self, available: u64, reserve: u64, work: Work, bytes: u64) -> io::Result<()> {
        let status = self.sample(available, reserve);
        if self.paused[work as usize] || bytes > status.headroom_bytes.saturating_sub(work.margin())
        {
            self.refusals = self.refusals.saturating_add(1);
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "archive capacity admission deferred",
            ));
        }
        self.held += bytes;
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Budget {
    reserve: u64,
    volumes: Arc<Mutex<HashMap<u64, SharedVolume>>>,
}

type SharedVolume = Arc<Mutex<Volume>>;

pub struct Reservation {
    volume: SharedVolume,
    bytes: u64,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if let Ok(mut v) = self.volume.lock() {
            v.held -= self.bytes;
        }
    }
}

fn unavailable<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("space manager unavailable")
}
impl Budget {
    // Never hold the shared map lock during a filesystem call on another device.
    fn volume(&self, path: &Path) -> io::Result<SharedVolume> {
        let device = path.metadata()?.dev();
        Ok(self
            .volumes
            .lock()
            .map_err(unavailable)?
            .entry(device)
            .or_default()
            .clone())
    }
    pub(crate) fn acquire(&self, path: &Path, work: Work, bytes: u64) -> io::Result<Reservation> {
        let volume = self.volume(path)?;
        volume.lock().map_err(unavailable)?.admit(
            fs4::available_space(path)?,
            self.reserve,
            work,
            bytes,
        )?;
        Ok(Reservation { volume, bytes })
    }
}

impl Archive {
    /// Configure before cloning any owner readers. Offline commands do not
    /// participate in this process-local policy.
    pub(crate) fn enable_admission(&mut self, reserve: u64) -> io::Result<()> {
        if self.budget.is_some() || Arc::strong_count(&self.copy_fence) != 1 {
            return Err(io::Error::other(
                "configure capacity before creating readers",
            ));
        }
        self.budget = Some(Budget {
            reserve,
            volumes: Default::default(),
        });
        self.space_status().map(|_| ())
    }
    pub fn space_status(&self) -> io::Result<Status> {
        let b = self
            .budget
            .as_ref()
            .ok_or_else(|| io::Error::other("capacity not configured"))?;
        let mut status = b
            .volume(&self.root)?
            .lock()
            .map_err(unavailable)?
            .sample(fs4::available_space(&self.root)?, b.reserve);
        status.wal_bytes = match self.root.join("archive.db-wal").metadata() {
            Ok(m) => m.len(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        Ok(status)
    }
    pub(crate) fn reserve(&self, work: Work, bytes: u64) -> io::Result<Option<Reservation>> {
        self.budget
            .as_ref()
            .map(|b| b.acquire(&self.root, work, bytes))
            .transpose()
    }
    /// A bounded, content-free status record must still be writable when
    /// maintenance pauses. Never consume the durable writer's reserve.
    pub fn reserve_status_write(&self) -> io::Result<Option<Reservation>> {
        self.reserve(Work::Facts, 16 * 1024)
    }
    pub fn maintenance(&self, bytes: u64) -> io::Result<Option<Reservation>> {
        self.reserve(Work::Maintenance, bytes)
    }
    pub(crate) fn reserve_at(&self, path: &Path, bytes: u64) -> io::Result<Option<Reservation>> {
        self.budget
            .as_ref()
            .map(|b| b.acquire(path, Work::Maintenance, bytes))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn thresholds_reserve_metadata_and_require_recovery_headroom() {
        let mut v = Volume::default();
        let reserve = DEFAULT_RESERVE;
        for (free, state) in [
            (900, State::Normal),
            (450, State::Elevated),
            (160, State::Pressure),
            (80, State::Critical),
            (0, State::Exhausted),
            (10, State::Recovering),
        ] {
            assert_eq!(v.sample(reserve + free * MIB, reserve).state, state);
        }
        assert!(v
            .admit(reserve + 10 * MIB, reserve, Work::Facts, 1)
            .is_err());
        assert!(v
            .admit(reserve + 80 * MIB, reserve, Work::Media, 1)
            .is_err());
        v.admit(reserve + 80 * MIB, reserve, Work::Facts, 8 * MIB)
            .unwrap();
        assert!(v
            .admit(reserve + 80 * MIB, reserve, Work::Facts, 73 * MIB)
            .is_err());
        assert!(v
            .admit(reserve + 200 * MIB, reserve, Work::Maintenance, 1)
            .is_err());
        v.admit(reserve + 200 * MIB, reserve, Work::Media, 4 * MIB)
            .unwrap();
        assert_eq!(v.sample(reserve + 1024 * MIB, reserve).state, State::Normal);
        assert!(v.admit(10, u64::MAX, Work::Facts, 1).is_err());
    }
    #[test]
    fn readers_share_device_reservations_and_release_on_error() -> anyhow::Result<()> {
        let t = tempfile::tempdir()?;
        let mut a = Archive::init(&t.path().join("a"), "test")?;
        a.enable_admission(0)?;
        let reader = a.reader()?;
        let before = a.space_status()?;
        if before.available_bytes < 512 * MIB {
            return Ok(());
        }
        let pin = reader.0.reserve_at(t.path(), MIB)?;
        assert_eq!(a.space_status()?.in_flight_bytes, MIB);
        assert!(a.maintenance(u64::MAX).is_err());
        drop(pin);
        assert_eq!(a.space_status()?.in_flight_bytes, 0);
        assert_eq!(a.space_status()?.refusals, 1);
        Ok(())
    }
    #[test]
    fn exhaustion_never_commits_a_fact_or_advances_a_scrub() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path().join("a");
        let mut a = Archive::init(&root, "lab")?;
        a.put_object(&b"object"[..])?;
        drop(a);
        let row=br#"{"account":"lab","uid":"one","producer":"test","generation":"g","record":"m","stream":"message","version":1,"observed":1,"payload":{}}"#.to_vec();
        let mut a = Archive::open_owner(&root, u64::MAX)?;
        let err = a.append(std::slice::from_ref(&row)).unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::StorageFull
        );
        assert!(a.scrub(1, 1).is_err());
        assert_eq!(a.scrub_status()?.progress.cycle, 0);
        assert_eq!(a.head()?, 0);
        assert_eq!(a.space_status()?.refusals, 2);
        drop(a);
        let mut a = Archive::open_owner(&root, 0)?;
        assert_eq!(a.append(&[row])?.inserted, 1);
        assert!(a.scrub(1, 1)?.cycle_finished);
        Ok(())
    }
}
