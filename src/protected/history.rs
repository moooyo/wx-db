//! Bounded local telemetry for owner-triggered jobs, never a trusted pin or
//! evidence about the currently mounted repository. Not part of a restore.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};
use wx_db::{
    journal::schema::now_unix_ms,
    protection::{Profile, Report, UnresolvedCustody},
    Archive,
};

const NAME: &str = "live-protection.json";

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Interrupted,
    Custody,
    StorageFull,
    Io,
    Protection,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    completed_ms: i64,
    manifest_id: String,
    cut: i64,
    object_revision: u64,
    coverage_revision: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    incarnation: String,
    profile: Profile,
    started_ms: i64,
    finished_ms: Option<i64>,
    failure: Option<Failure>,
    consecutive_failures: u64,
    last_strict: Option<Point>,
    last_salvage: Option<Point>,
}

impl History {
    pub fn load(root: &Path, a: &Archive) -> Result<Option<Self>> {
        let path = root.join(NAME);
        match fs::symlink_metadata(&path) {
            Ok(m) => ensure!(
                m.is_file() && m.len() <= 4096,
                "invalid protection telemetry"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let mut state: Self = serde_json::from_reader(File::open(path)?.take(4097))?;
        ensure!(
            state.incarnation == a.identity().incarnation,
            "foreign protection telemetry"
        );
        for point in state.last_strict.iter().chain(&state.last_salvage) {
            ensure!(
                uuid::Uuid::parse_str(&point.manifest_id)?.to_string() == point.manifest_id
                    && (0..=a.head()?).contains(&point.cut)
                    && (0..=point.cut).contains(&point.coverage_revision)
                    && point.object_revision <= a.object_revision()? as u64,
                "invalid historical cut"
            );
        }
        if state.finished_ms.is_none() {
            state.interrupted();
        }
        Ok(Some(state))
    }

    pub fn strict_lag(&self, head: i64, objects: i64) -> Option<serde_json::Value> {
        let point = self.last_strict.as_ref()?;
        let facts = head.checked_sub(point.cut)?;
        let originals = (objects as u64).checked_sub(point.object_revision)?;
        let age = now_unix_ms()
            .checked_sub(point.completed_ms)
            .filter(|t| *t >= 0);
        Some(serde_json::json!({"facts":facts,"originals":originals,"age_ms":age}))
    }

    pub fn failed(&self) -> bool {
        self.failure.is_some()
    }

    pub fn start(a: &Archive, profile: Profile, last: Option<Self>) -> Self {
        Self {
            incarnation: a.identity().incarnation.clone(),
            profile,
            started_ms: now_unix_ms(),
            finished_ms: None,
            failure: None,
            consecutive_failures: last.as_ref().map_or(0, |h| h.consecutive_failures),
            last_strict: last.as_ref().and_then(|h| h.last_strict.clone()),
            last_salvage: last.and_then(|h| h.last_salvage),
        }
    }

    pub fn interrupted(&mut self) {
        self.failure = Some(Failure::Interrupted);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }

    pub fn finish(&mut self, result: &Result<Report>) {
        let completed_ms = now_unix_ms();
        self.finished_ms = Some(completed_ms);
        match result {
            Ok(r) => {
                let point = Point {
                    completed_ms,
                    manifest_id: r.manifest_id.clone(),
                    cut: r.cut,
                    object_revision: r.object_revision,
                    coverage_revision: r.coverage_revision,
                };
                match r.profile {
                    Profile::Strict => self.last_strict = Some(point),
                    Profile::Salvage => self.last_salvage = Some(point),
                }
                self.consecutive_failures = 0;
            }
            Err(e) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.failure = Some(if e.is::<UnresolvedCustody>() {
                    Failure::Custody
                } else if let Some(io) = e.downcast_ref::<std::io::Error>() {
                    if io.kind() == std::io::ErrorKind::StorageFull {
                        Failure::StorageFull
                    } else {
                        Failure::Io
                    }
                } else {
                    Failure::Protection
                });
            }
        }
    }

    pub fn persist(&self, root: &Path, a: &Archive) -> Result<()> {
        let _reservation = a.reserve_status_write()?;
        let mut tmp = tempfile::NamedTempFile::new_in(root)?;
        tmp.write_all(&serde_json::to_vec(self)?)?;
        tmp.as_file().sync_all()?;
        tmp.persist(root.join(NAME))?;
        File::open(root)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfinished_job_is_not_success_and_foreign_history_is_refused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("first");
        let a = Archive::init(&root, "test")?;
        let started = History::start(&a, Profile::Strict, None);
        started.persist(&root, &a)?;
        let other = temp.path().join("second");
        let b = Archive::init(&other, "test")?;
        fs::copy(root.join(NAME), other.join(NAME))?;
        assert!(History::load(&other, &b).is_err());
        drop(a);
        let a = Archive::open(&root)?;
        let state = History::load(&root, &a)?.unwrap();
        assert!(matches!(state.failure, Some(Failure::Interrupted)));
        assert_eq!(state.consecutive_failures, 1);
        assert!(state.strict_lag(0, 0).is_none());
        let mut next = History::start(&a, Profile::Salvage, Some(state));
        next.finish(&Err(UnresolvedCustody.into()));
        next.persist(&root, &a)?;
        let saved = History::load(&root, &a)?.unwrap();
        assert_eq!(saved.consecutive_failures, 2);
        assert!(matches!(saved.failure, Some(Failure::Custody)));
        assert!(saved.last_strict.is_none() && saved.last_salvage.is_none());
        Ok(())
    }
}
