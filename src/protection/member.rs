//! A checked path to one logical original, not an assertion about the health
//! of every other encrypted object, or an authorization to reclaim anything.
use super::{now_unix_ms, read_line, snapshot_from, Member, Ref, Root, Store, LINE, SEGMENT};
use crate::{
    custody::RepairRequest,
    model::validate_hash,
    recovery::{independent, Object},
    Archive,
};
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::{
    io::{self, BufRead, BufReader, Seek},
    path::Path,
};

#[derive(Debug, Serialize)]
pub struct VerifiedMember {
    pub point: String,
    pub manifest_id: String,
    pub archive: String,
    pub source_incarnation: String,
    pub revision: u64,
    pub object: Object,
    pub codec: String,
    pub verified_ms: i64,
    pub authorizes_reclamation: bool,
}

#[derive(Debug, Serialize)]
pub struct PointRepair {
    pub source: VerifiedMember,
    pub destination_incarnation: String,
    pub replaced_generation: u64,
    pub installed_generation: u64,
}

pub(super) fn index_reader(
    store: &Store,
    index_ref: &Ref,
    publications: u64,
) -> Result<BufReader<std::fs::File>> {
    let mut index = tempfile::tempfile()?;
    let bound = publications.div_ceil(SEGMENT).saturating_mul(LINE);
    store.read(index_ref, bound, &mut index)?;
    index.rewind()?;
    Ok(BufReader::new(index))
}

// Only the segment named by the frozen publication revision is needed. Check
// its complete row order, including a possible short final segment.
pub(super) fn locate(
    store: &Store,
    index_ref: &Ref,
    publications: u64,
    revision: u64,
) -> Result<Member> {
    ensure!(
        revision > 0 && revision <= publications,
        "invalid member revision"
    );
    let wanted = (revision - 1) / SEGMENT;
    let mut index = index_reader(store, index_ref, publications)?;
    let mut selected = None;
    for n in 0..publications.div_ceil(SEGMENT) {
        let reference: Ref = read_line(&mut index)?;
        if n == wanted {
            selected = Some(reference);
        }
    }
    ensure!(index.fill_buf()?.is_empty(), "extra index entries");
    let start = wanted * SEGMENT;
    let count = SEGMENT.min(publications - start);
    let mut segment = Vec::new();
    store.read(
        &selected.context("missing segment")?,
        LINE * count,
        &mut segment,
    )?;
    let mut input = segment.as_slice();
    let mut found = None;
    for offset in 1..=count {
        let member: Member = read_line(&mut input)?;
        ensure!(member.revision == start + offset, "unordered segment");
        if member.revision == revision {
            found = Some(member);
        }
    }
    ensure!(input.is_empty(), "extra segment members");
    found.context("missing member")
}

struct CheckedPath {
    store: Store,
    member: Member,
    root: Root,
}

impl CheckedPath {
    fn report(self, point: &str, verified_ms: i64) -> VerifiedMember {
        let Self { root, member, .. } = self;
        VerifiedMember {
            point: point.into(),
            manifest_id: root.manifest_id,
            archive: root.archive,
            source_incarnation: root.source_incarnation,
            revision: member.revision,
            object: Object {
                hash: member.hash,
                bytes: member.bytes,
            },
            codec: member.codec,
            verified_ms,
            authorizes_reclamation: false,
        }
    }
}

fn checked_path(
    repo: &Path,
    point: &str,
    identity: &Path,
    hash: &str,
    request: Option<&RepairRequest>,
) -> Result<CheckedPath> {
    validate_hash(hash)?;
    let store = Store::open(repo, identity, false)?;
    let root = store.root(point)?;
    if let Some(r) = request {
        ensure!(
            root.archive == r.archive.uid && root.account == r.archive.account,
            "repair source belongs to another archive"
        );
    }
    let work = tempfile::tempdir()?;
    let db = snapshot_from(
        &store,
        &root,
        &work.path().join("archive.db"),
        super::Profile::Strict,
        None,
    )?;
    // Recovery enumerates all rows. Here the publication key is a positive
    // integer primary key, so count and upper bound prove the same continuity.
    let (count, last): (u64, u64) = db.query_row(
        "SELECT (SELECT count(*) FROM blob_publications),
                coalesce(max(revision),0) FROM blob_publications",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    ensure!(
        count == root.object_revision && last == count,
        "publication sequence discontinuity"
    );
    let (revision, bytes): (u64, u64) = db
        .query_row(
            "SELECT revision,bytes FROM blob_identities
             JOIN blob_publications USING(blob_id) WHERE digest=?",
            [hex::decode(hash)?],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .context("original not published at this point")?;
    let object = Object {
        hash: hash.into(),
        bytes,
    };
    if let Some(r) = request {
        ensure!(object == r.object, "repair object differs from snapshot");
    }
    let member = locate(&store, &root.index, root.object_revision, revision)?;
    ensure!(
        member.hash == hash && member.bytes == bytes,
        "segment disagrees with frozen database"
    );
    Ok(CheckedPath {
        store,
        member,
        root,
    })
}

/// Verify a precise member without relying on a live archive or repository writer marker.
pub fn verify_member(
    repo: &Path,
    point: &str,
    identity: &Path,
    hash: &str,
) -> Result<VerifiedMember> {
    let checked = checked_path(repo, point, identity, hash, None)?;
    checked.store.decode(&checked.member, io::sink())?;
    Ok(checked.report(point, now_unix_ms()?))
}

impl Archive {
    /// Recovery evidence may predate a restore, but only a fresh request from
    /// this destination can authorize installation under the current owner.
    pub fn repair_from_point(
        &mut self,
        request: &RepairRequest,
        repo: &Path,
        point: &str,
        identity: &Path,
    ) -> Result<PointRepair> {
        self.require_store()?;
        ensure!(
            self.repair_request(&request.object.hash)? == *request,
            "stale or mismatched repair request"
        );
        independent(&self.root, repo)?;
        independent(&self.root, identity)?;
        ensure!(
            !std::env::temp_dir()
                .canonicalize()?
                .starts_with(self.root.canonicalize()?),
            "use scratch space outside the archive"
        );
        let checked = checked_path(repo, point, identity, &request.object.hash, Some(request))?;
        // Stream directly to the installer's private, unsealed file. A failed
        // age footer, length or hash must not authorize even a complete prefix.
        let mut verified_ms = 0;
        self.repair_with(request, |file| {
            checked.store.decode(&checked.member, &mut *file)?;
            file.rewind()?;
            let object = crate::recovery::transfer(file, io::sink())?;
            verified_ms = now_unix_ms()?;
            Ok(object)
        })?;
        let source = checked.report(point, verified_ms);
        let installed_generation: u64 = self.db.query_row(
            "SELECT generation FROM local_copies
             JOIN blob_identities USING(blob_id) WHERE digest=?",
            [hex::decode(&request.object.hash)?],
            |row| row.get(0),
        )?;
        ensure!(
            installed_generation > request.generation,
            "local replacement did not advance"
        );
        self.object(&request.object.hash)?;
        Ok(PointRepair {
            source,
            destination_incarnation: self.identity().incarnation.clone(),
            replaced_generation: request.generation,
            installed_generation,
        })
    }
}
