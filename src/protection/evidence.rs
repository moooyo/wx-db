//! Owner-observed drill history, not a trust root. A label cannot prove an
//! independent failure domain. A member check still needs the external pin,
//! identity and actual encrypted bytes; no receipt or deletion is authorized.
use super::{drill, now_unix_ms, verify_member, Drill, Profile, VerifiedMember};
use crate::{
    archive::{anchor, validate_name},
    recovery::{independent, validate_uuid},
    Archive, Fact,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;

const PRODUCER: &str = "owner-recovery";
const RECORD: &str = "recovery_drill";
const REVOKE: &str = "recovery_revocation";

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revocation {
    pub drill_id: String,
    pub point: String,
    pub reason: String,
    pub revoked_ms: i64,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceState {
    Current,
    Historical,
    Expired,
    ClockError,
    Revoked,
}

#[derive(Debug, Serialize)]
pub struct Evidence {
    pub drill: Drill,
    pub state: EvidenceState,
    pub revocation: Option<Revocation>,
    pub independent_domain_verified: bool,
    pub authorizes_reclamation: bool,
}

#[derive(Debug, Serialize)]
pub struct CheckedEvidence {
    pub evidence: Evidence,
    pub member: VerifiedMember,
}

fn state(drill: &Drill, incarnation: &str, revoked: bool, now: i64) -> EvidenceState {
    if revoked {
        EvidenceState::Revoked
    } else if drill.point.source_incarnation != incarnation {
        EvidenceState::Historical
    } else if now < drill.completed_ms {
        EvidenceState::ClockError
    } else if now >= drill.expires_ms {
        EvidenceState::Expired
    } else {
        EvidenceState::Current
    }
}

impl Archive {
    fn evidence_uid(&self, stream: &str, id: &str) -> String {
        anchor(&["recovery-evidence:1", &self.identity().uid, stream, id])
    }

    fn append_evidence(
        &mut self,
        stream: &str,
        id: &str,
        observed: i64,
        entry: impl Serialize,
    ) -> Result<()> {
        let fact = Fact {
            uid: self.evidence_uid(stream, id),
            account: self.identity().account.clone(),
            producer: PRODUCER.into(),
            generation: self.identity().incarnation.clone(),
            stream: stream.into(),
            record: id.into(),
            version: 1,
            observed,
            payload: json!({"entry":entry,"resources":{"version":1,"complete":true,"items":[]}}),
        };
        self.append_recovery_event(&fact)
    }

    fn read_evidence(&self, stream: &str, id: &str) -> Result<Option<Fact>> {
        let uid = self.evidence_uid(stream, id);
        let Some(bytes) = self.raw(&uid)? else {
            return Ok(None);
        };
        let f = Fact::parse(&bytes)?;
        ensure!(
            f.uid == uid
                && f.producer == PRODUCER
                && f.account == self.identity().account
                && f.stream == stream
                && f.record == id
                && f.version == 1,
            "wrong drill evidence subject"
        );
        Ok(Some(f))
    }

    /// Record only a strict restoration actually performed by this call.
    /// The new fact is necessarily *after* the tested cut.
    pub fn record_drill(
        &mut self,
        repo: &Path,
        point: &str,
        identity: &Path,
        domain: &str,
        valid_seconds: u32,
    ) -> Result<Drill> {
        independent(&self.root, repo)?;
        independent(&self.root, identity)?;
        let d = drill(repo, point, identity, domain, valid_seconds)?;
        ensure!(
            d.point.archive == self.identity().uid
                && d.point.source_incarnation == self.identity().incarnation,
            "drill does not belong to this archive incarnation"
        );
        self.append_evidence(RECORD, &d.drill_id, d.completed_ms, &d)?;
        Ok(d)
    }

    pub fn drill_status(&self, id: &str) -> Result<Evidence> {
        validate_uuid(id, "drill id")?;
        let f = self.read_evidence(RECORD, id)?.context("unknown drill")?;
        let d: Drill = serde_json::from_value(f.payload["entry"].clone())?;
        validate_name(&d.declared_domain)?;
        crate::model::validate_hash(&d.point.point)?;
        validate_uuid(&d.point.manifest_id, "manifest id")?;
        validate_uuid(&d.restored_incarnation, "restored incarnation")?;
        ensure!(
            d.drill_id == id
                && d.point.archive == self.identity().uid
                && d.point.source_incarnation == f.generation
                && d.restored_incarnation != f.generation
                && f.observed == d.completed_ms
                && d.completed_ms > 0
                && d.expires_ms > d.completed_ms
                && d.expires_ms - d.completed_ms <= 31_536_000_000
                && d.point.profile == Profile::Strict
                && d.point.complete
                && d.point.gaps == Default::default()
                && d.point.verified_objects == d.point.object_revision
                && d.catalog.consumed == d.point.cut
                && !d.point.authorizes_reclamation
                && !d.authorizes_reclamation,
            "inconsistent drill evidence"
        );
        let revocation = if let Some(f) = self.read_evidence(REVOKE, id)? {
            let rev: Revocation = serde_json::from_value(f.payload["entry"].clone())?;
            validate_name(&rev.reason)?;
            ensure!(
                f.generation == d.point.source_incarnation
                    && rev.drill_id == id
                    && rev.point == d.point.point
                    && rev.revoked_ms == f.observed,
                "inconsistent revocation"
            );
            Some(rev)
        } else {
            None
        };
        let state = state(
            &d,
            &self.identity().incarnation,
            revocation.is_some(),
            now_unix_ms()?,
        );
        Ok(Evidence {
            drill: d,
            state,
            revocation,
            independent_domain_verified: false,
            authorizes_reclamation: false,
        })
    }

    pub fn revoke_drill(&mut self, id: &str, reason: &str) -> Result<Evidence> {
        validate_name(reason)?;
        let evidence = self.drill_status(id)?;
        if let Some(ref prior) = evidence.revocation {
            ensure!(
                prior.reason == reason,
                "revocation already recorded with another reason"
            );
            return Ok(evidence);
        }
        ensure!(
            evidence.drill.point.source_incarnation == self.identity().incarnation,
            "cannot revoke a historical incarnation"
        );
        let now = now_unix_ms()?;
        self.append_evidence(
            REVOKE,
            id,
            now,
            Revocation {
                drill_id: id.into(),
                point: evidence.drill.point.point,
                reason: reason.into(),
                revoked_ms: now,
            },
        )?;
        self.drill_status(id)
    }

    /// Never infer coverage from a cut or an old report. A wrong key, outage or
    /// failed verification returns no positive result and never extends the TTL.
    pub fn check_drill_member(
        &self,
        id: &str,
        repo: &Path,
        point: &str,
        identity: &Path,
        hash: &str,
    ) -> Result<CheckedEvidence> {
        let e = self.drill_status(id)?;
        ensure!(
            e.state == EvidenceState::Current && e.drill.point.point == point,
            "inactive drill or wrong point"
        );
        let member = verify_member(repo, point, identity, hash)?;
        let evidence = self.drill_status(id)?;
        let p = &evidence.drill.point;
        ensure!(
            evidence.state == EvidenceState::Current
                && p.point == member.point
                && p.archive == member.archive
                && p.manifest_id == member.manifest_id
                && p.source_incarnation == member.source_incarnation,
            "member outside current drill"
        );
        Ok(CheckedEvidence { evidence, member })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{protection, Catalog};
    use age::{secrecy::ExposeSecret, x25519};
    use std::fs;

    #[test]
    fn strict_drill_is_point_bound_expiring_revocable_and_historical_after_restore() -> Result<()> {
        let t = tempfile::tempdir()?;
        let dir = t.path();
        let root = dir.join("a");
        let repo = dir.join("repo");
        let key = dir.join("key");
        fs::write(
            &key,
            x25519::Identity::generate().to_string().expose_secret(),
        )?;
        let mut a = Archive::init(&root, "lab")?;
        let hash = a.put_object(&b"tested"[..])?.hash;
        let p = a.protect(&repo, &key)?.point;
        let late = a.put_object(&b"after"[..])?.hash;
        let newer = a.protect(&repo, &key)?.point;
        let mut foreign = Archive::init(&dir.join("foreign"), "lab")?;
        assert!(foreign
            .record_drill(&repo, &p, &key, "operator", 300)
            .is_err());
        assert_eq!(foreign.head()?, 0);
        let event = a.record_drill(&repo, &p, &key, "operator", 300)?;
        let id = &event.drill_id;
        assert_eq!(event.point.cut, 0);
        assert_eq!(a.head()?, 1);
        let instance = &a.identity().incarnation;
        assert_eq!(
            state(&event, instance, false, event.completed_ms - 1),
            EvidenceState::ClockError
        );
        assert_eq!(
            state(&event, instance, false, event.expires_ms - 1),
            EvidenceState::Current
        );
        assert_eq!(
            state(&event, instance, false, event.expires_ms),
            EvidenceState::Expired
        );
        assert!(a
            .check_drill_member(id, &repo, &newer, &key, &hash)
            .is_err());
        assert!(a.check_drill_member(id, &repo, &p, &key, &late).is_err());
        assert!(
            !a.check_drill_member(id, &repo, &p, &key, &hash)?
                .evidence
                .independent_domain_verified
        );
        let recorded = a.protect(&repo, &key)?.point;
        let (restored, _) = protection::restore(&repo, &recorded, &key, &dir.join("b"))?;
        assert_eq!(restored.drill_status(id)?.state, EvidenceState::Historical);
        assert!(restored
            .check_drill_member(id, &repo, &p, &key, &hash)
            .is_err());
        assert!(Catalog::open(&a)?.issues()?.is_empty());
        let mut fake = a.read_evidence(RECORD, id)?.unwrap();
        fake.uid = "fake".into();
        fake.record = "different".into();
        assert!(a.append(&[serde_json::to_vec(&fake)?]).is_err());
        assert_eq!(a.head()?, 1);
        drop(a);
        let mut a = Archive::open(&root)?;
        assert_eq!(a.drill_status(id)?.state, EvidenceState::Current);
        a.revoke_drill(id, "copy lost")?;
        assert_eq!(
            a.revoke_drill(id, "copy lost")?.state,
            EvidenceState::Revoked
        );
        assert!(a.revoke_drill(id, "different").is_err());
        assert!(a.check_drill_member(id, &repo, &p, &key, &hash).is_err());
        assert_eq!(a.head()?, 2);
        let last = a.protect(&repo, &key)?.point;
        let (copy, _) = protection::restore(&repo, &last, &key, &dir.join("c"))?;
        assert_eq!(copy.drill_status(id)?.state, EvidenceState::Revoked);
        Ok(())
    }
}
