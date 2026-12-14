//! Owner-operated delivery over a trusted, ordered duplex channel. No remote paths on the wire.
use crate::{
    archive::{Identity, Receipt},
    delivery,
    journal::{
        schema::{now_unix_ms, sha256_hex},
        Journal,
    },
    model::validate_hash,
    recovery::{transfer, Object},
    Archive, Fact,
};
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    future::Future,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const CHUNK: u64 = 4 * 1024 * 1024;
const MAX_BATCH: usize = 16 * 1024 * 1024;
const MAX_HEADER: u64 = 1024 * 1024;
pub(crate) const MAX_OBJECT: u64 = 2 * 1024 * 1024 * 1024;
const MAX_MESSAGE_BYTES: usize = 256;
pub const PROTOCOL: &str = "wx-delivery-4";

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FactConflictCode {
    UidConflict,
    VersionConflict,
}
impl FactConflictCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UidConflict => "uid_conflict",
            Self::VersionConflict => "version_conflict",
        }
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
pub struct Offer {
    obligation: String,
    observation: String,
    slot: String,
    hash: String,
    bytes: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Facts {
        length: usize,
    },
    Probe {
        offer: Offer,
    },
    Chunk {
        offer: Offer,
        offset: u64,
        length: usize,
    },
}
#[derive(Serialize, Deserialize)]
struct Header {
    target: Identity,
    operation: Operation,
}
pub struct Request {
    header: Header,
    body: Vec<u8>,
}
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Facts {
        receipt: Receipt,
    },
    FactConflict {
        uid: String,
        code: FactConflictCode,
        message: String,
    },
    Progress {
        next: u64,
    },
    Verified {
        offer: Offer,
    },
    OversizedPartial {
        offer: Offer,
    },
    UnownedPartial {
        offer: Offer,
    },
    PartialReset {
        offer: Offer,
    },
    RemoteObjectCorrupt {
        offer: Offer,
        message: String,
    },
    TransientError {
        message: String,
    },
}
impl Reply {
    pub fn published_object(&self) -> bool {
        matches!(self, Self::Verified { .. })
    }
}

fn sanitize_message(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let mut end = trimmed.len().min(MAX_MESSAGE_BYTES);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

fn transient_reply(err: impl fmt::Display) -> Reply {
    Reply::TransientError {
        message: sanitize_message(&err.to_string(), "transient receiver IO error"),
    }
}

async fn line<R: AsyncBufRead + Unpin, T: DeserializeOwned>(input: &mut R) -> Result<T> {
    let mut raw = Vec::new();
    input.take(MAX_HEADER).read_until(b'\n', &mut raw).await?;
    ensure!(
        raw.last() == Some(&b'\n'),
        "truncated or oversized delivery header"
    );
    Ok(serde_json::from_slice(&raw)?)
}
async fn write_json(out: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> Result<()> {
    let mut raw = serde_json::to_vec(value)?;
    ensure!(
        raw.len() < MAX_HEADER as usize,
        "delivery header exceeds budget"
    );
    raw.push(b'\n');
    out.write_all(&raw).await?;
    out.flush().await?;
    Ok(())
}

/// The channel first discloses only the receiver identity, not producer content.
/// No archive transaction or view lock is held while waiting for a frame.
pub async fn receive<R, W, F, Fut>(
    identity: Identity,
    mut input: R,
    mut out: W,
    mut apply: F,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    F: FnMut(Request) -> Fut,
    Fut: Future<Output = Result<Reply>>,
{
    write_json(&mut out, &(PROTOCOL, &identity)).await?;
    loop {
        if input.fill_buf().await?.is_empty() {
            return Ok(());
        }
        let header: Header = line(&mut input).await?;
        ensure!(header.target == identity, "destination changed");
        let size = match &header.operation {
            Operation::Facts { length } => {
                ensure!((1..=MAX_BATCH).contains(length), "invalid batch length");
                *length
            }
            Operation::Probe { .. } => 0,
            Operation::Chunk { length, .. } => {
                ensure!(
                    (1..=CHUNK as usize).contains(length),
                    "invalid chunk length"
                );
                *length
            }
        };
        let mut body = vec![0; size];
        input.read_exact(&mut body).await?;
        let result = apply(Request { header, body }).await?;
        write_json(&mut out, &(&identity, result)).await?;
    }
}

fn is_transient_storage_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.is::<rusqlite::Error>() || cause.is::<std::io::Error>())
}

pub fn apply(a: &mut Archive, request: Request) -> Result<Reply> {
    ensure!(
        a.identity() == &request.header.target,
        "destination changed"
    );
    match request.header.operation {
        Operation::Facts { .. } => match delivery::receive(a, request.body.as_slice()) {
            Ok(receipt) => Ok(Reply::Facts { receipt }),
            Err(err) => {
                if let Some(conflict) = err.downcast_ref::<crate::provenance::Conflict>() {
                    let (uid, code) = match conflict {
                        crate::provenance::Conflict::Uid(uid) => {
                            (uid.clone(), FactConflictCode::UidConflict)
                        }
                        crate::provenance::Conflict::Version(uid) => {
                            (uid.clone(), FactConflictCode::VersionConflict)
                        }
                    };
                    return Ok(Reply::FactConflict {
                        uid,
                        code,
                        message: sanitize_message(&err.to_string(), "permanent fact conflict"),
                    });
                }
                if is_transient_storage_error(&err) {
                    return Ok(transient_reply(err));
                }
                Err(err)
            }
        },
        Operation::Probe { offer } => upload(a, offer, None),
        Operation::Chunk { offer, offset, .. } => upload(a, offer, Some((offset, &request.body))),
    }
}

enum ExistingObject {
    Absent,
    Verified,
    Missing,
    Corrupt(String),
    Transient(anyhow::Error),
}

fn check_existing_vault_object(
    vault_path: &Path,
    expected: &Object,
    recorded_bytes: Option<u64>,
) -> ExistingObject {
    if let Some(db_bytes) = recorded_bytes {
        if db_bytes != expected.bytes {
            return ExistingObject::Corrupt(format!(
                "recorded object size mismatch: expected {}, database has {db_bytes}",
                expected.bytes
            ));
        }
    }
    let meta = match fs::symlink_metadata(vault_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return if recorded_bytes.is_some() {
                ExistingObject::Missing
            } else {
                ExistingObject::Absent
            };
        }
        Err(err) => return ExistingObject::Transient(err.into()),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return ExistingObject::Corrupt(
            "existing original in remote object store is not a regular file".into(),
        );
    }
    if meta.len() != expected.bytes {
        return ExistingObject::Corrupt(format!(
            "existing original length mismatch: expected {}, got {}",
            expected.bytes,
            meta.len()
        ));
    }
    let file = match File::open(vault_path) {
        Ok(file) => file,
        Err(err) => return ExistingObject::Transient(err.into()),
    };
    let actual = match transfer(file, std::io::sink()) {
        Ok(actual) => actual,
        Err(err) => return ExistingObject::Transient(err),
    };
    if actual != *expected {
        return ExistingObject::Corrupt(format!(
            "existing original digest mismatch: expected {}, got {}",
            expected.hash, actual.hash
        ));
    }
    if recorded_bytes.is_some() {
        ExistingObject::Verified
    } else {
        // File exists and matches expected bytes without a DB row; let publish_verified record it.
        ExistingObject::Absent
    }
}

fn upload(a: &mut Archive, offer: Offer, chunk: Option<(u64, &[u8])>) -> Result<Reply> {
    validate_hash(&offer.hash)?;
    crate::archive::validate_name(&offer.obligation)?;
    ensure!(offer.bytes <= MAX_OBJECT, "object exceeds delivery limit");
    let raw_obs = match a.raw(&offer.observation) {
        Ok(Some(raw)) => raw,
        Ok(None) => anyhow::bail!("resource observation not received"),
        Err(err) => return Ok(transient_reply(err)),
    };
    let fact = Fact::parse(&raw_obs)?;
    ensure!(
        crate::vault::transfer_key(&fact, Some(&offer.slot), offer.bytes)?.1 == offer.hash,
        "resource binding mismatch"
    );
    let expected = Object {
        hash: offer.hash.clone(),
        bytes: offer.bytes,
    };
    if let Err(e) = a.require_store() {
        return Ok(transient_reply(e));
    }
    // Only one block is admitted at a time. A durable prefix is already
    // charged to physical free space. Refusal never changes the claim or file.
    let block = chunk.map_or_else(|| offer.bytes.min(CHUNK), |(_, bytes)| bytes.len() as u64);
    let _space = match a.reserve(crate::capacity::Work::Media, block + 1024 * 1024) {
        Ok(lease) => lease,
        Err(err) => return Ok(transient_reply(err)),
    };
    let objects_dir = a.root.join("objects");
    ensure!(
        !objects_dir.is_symlink(),
        "unexpected object directory link"
    );
    let shard_dir = objects_dir.join(&offer.hash[..2]);
    ensure!(!shard_dir.is_symlink(), "unexpected object shard link");
    let vault_path = shard_dir.join(&offer.hash);

    let dir = a.root.join("incoming");
    ensure!(!dir.is_symlink(), "unexpected incoming link");
    let path = dir.join(format!("{}.part", offer.hash));
    match fs::symlink_metadata(&path) {
        Ok(m) if !m.is_file() => return Ok(Reply::UnownedPartial { offer }),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Ok(transient_reply(e)),
        _ => {}
    }

    if a.db
        .prepare_cached("SELECT 1 FROM install_intents WHERE digest=?")?
        .exists([hex::decode(&offer.hash)?])?
    {
        a.resume_installs()?;
        if a.db
            .prepare_cached("SELECT 1 FROM install_intents WHERE digest=?")?
            .exists([hex::decode(&offer.hash)?])?
        {
            return Ok(Reply::UnownedPartial { offer });
        }
    }
    let recorded_bytes = match crate::vault::published_size(&a.db, &offer.hash) {
        Ok(row) => row,
        Err(err) => return Ok(transient_reply(err)),
    };

    let existing = check_existing_vault_object(&vault_path, &expected, recorded_bytes);
    if let Err(e) = a.require_store() {
        return Ok(transient_reply(e));
    }
    match existing {
        ExistingObject::Absent => {}
        ExistingObject::Verified => {
            if crate::vault::quarantined(&a.db, &offer.hash)? {
                crate::vault::verified(&a.db, &offer.hash)?;
            }
            // Never delete an unclaimed file just because an original is available.
            let digest = hex::decode(&offer.hash)?;
            if a.db
                .prepare_cached("SELECT 1 FROM incoming_claims WHERE digest=?")?
                .exists([&digest])?
            {
                if path.try_exists()? {
                    fs::remove_file(&path)?;
                }
                a.db.execute("DELETE FROM incoming_claims WHERE digest=?", [&digest])?;
            }
            return Ok(Reply::Verified { offer });
        }
        ExistingObject::Missing => {
            crate::vault::quarantine(&a.db, &offer.hash, "missing")?;
            return Ok(Reply::RemoteObjectCorrupt {
                offer,
                message: "existing original is missing from remote object store".into(),
            });
        }
        ExistingObject::Corrupt(message) => {
            // An incorrect offered length is not evidence about local health.
            if recorded_bytes == Some(expected.bytes) {
                crate::vault::quarantine(&a.db, &offer.hash, "damaged")?;
            }
            // Never overwrite or remove a pre-existing damaged remote original.
            return Ok(Reply::RemoteObjectCorrupt {
                offer,
                message: sanitize_message(&message, "existing remote original failed verification"),
            });
        }
        ExistingObject::Transient(err) => return Ok(transient_reply(err)),
    }

    if let Err(err) = fs::create_dir_all(&dir) {
        return Ok(transient_reply(err));
    }
    if let Some((offset, _)) = chunk {
        ensure!(
            offset == 0 || path.try_exists()?,
            "unexpected initial object offset"
        );
    }
    let digest = hex::decode(&offer.hash)?;
    let claimed =
        a.db.prepare_cached("SELECT 1 FROM incoming_claims WHERE digest=? AND bytes=?")?
            .exists(rusqlite::params![digest, offer.bytes])?;
    if !claimed {
        if path.try_exists()?
            || a.db
                .prepare_cached("SELECT 1 FROM incoming_claims WHERE digest=?")?
                .exists([&digest])?
        {
            return Ok(Reply::UnownedPartial { offer });
        }
        a.db.execute(
            "INSERT INTO incoming_claims VALUES(?,?,?,?)",
            rusqlite::params![digest, offer.bytes, offer.observation, offer.slot],
        )?;
    }
    let mut file = match OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) => return Ok(transient_reply(err)),
    };
    let metadata = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => return Ok(transient_reply(err)),
    };
    ensure!(metadata.is_file(), "unexpected partial file type");
    let mut next = metadata.len();
    if next > offer.bytes {
        // Keep suspect bytes for inspection. Never truncate on an unproven size claim.
        return Ok(Reply::OversizedPartial { offer });
    }
    if let Some((offset, data)) = chunk {
        ensure!(
            offset == next
                && !data.is_empty()
                && data.len() as u64 <= CHUNK.min(offer.bytes - next),
            "unexpected object offset or length"
        );
        if let Err(err) = (|| -> std::io::Result<()> {
            file.write_all(data)?;
            file.sync_all()?;
            File::open(&dir)?.sync_all()?;
            File::open(&a.root)?.sync_all()?;
            Ok(())
        })() {
            return Ok(transient_reply(err));
        }
        next += data.len() as u64;
    }
    if next < offer.bytes {
        return Ok(Reply::Progress { next });
    }
    if let Err(err) = file.rewind() {
        return Ok(transient_reply(err));
    }
    let actual = match transfer(&mut file, std::io::sink()) {
        Ok(actual) => actual,
        Err(err) => return Ok(transient_reply(err)),
    };
    // A broken prefix must not poison all future retries. Keep the producer copy pending.
    if actual != expected {
        if let Err(err) = file.set_len(0).and_then(|_| file.sync_all()) {
            return Ok(transient_reply(err));
        }
        return Ok(Reply::PartialReset { offer });
    }
    drop(file);
    if let Err(err) = a.publish_verified(&path, expected.clone()) {
        if let ExistingObject::Corrupt(message) =
            check_existing_vault_object(&vault_path, &expected, None)
        {
            return Ok(Reply::RemoteObjectCorrupt {
                offer,
                message: sanitize_message(&message, "existing remote original failed verification"),
            });
        }
        return Ok(transient_reply(err));
    }
    Ok(Reply::Verified { offer })
}

#[derive(Default, Debug, Serialize)]
pub struct Progress {
    pub facts: usize,
    pub rejected_facts: usize,
    pub coverage: usize,
    pub rejected_coverage: usize,
    pub verified: usize,
    pub sent_bytes: u64,
    pub resumed_at: u64,
    pub failed_objects: usize,
}
impl Progress {
    pub fn idle(&self) -> bool {
        self.facts == 0
            && self.rejected_facts == 0
            && self.coverage == 0
            && self.rejected_coverage == 0
            && self.verified == 0
            && self.sent_bytes == 0
            && self.failed_objects == 0
    }
}

#[derive(Debug)]
struct TargetMismatch;
impl fmt::Display for TargetMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unexpected receipt target")
    }
}
impl std::error::Error for TargetMismatch {}

struct Channel<R, W> {
    input: R,
    out: W,
    target: Identity,
}
impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Channel<R, W> {
    async fn send(&mut self, operation: Operation, body: &[u8]) -> Result<Reply> {
        write_json(
            &mut self.out,
            &Header {
                target: self.target.clone(),
                operation,
            },
        )
        .await?;
        self.out.write_all(body).await?;
        self.out.flush().await?;
        let (target, reply): (Identity, Reply) = line(&mut self.input).await?;
        if target != self.target {
            return Err(TargetMismatch.into());
        }
        Ok(reply)
    }
}

fn read_staged_chunk(j: &Journal, hash: &str, byte_len: u64, offset: u64) -> Result<Vec<u8>> {
    let mut file = j.open_staged(hash, byte_len)?;
    file.seek(SeekFrom::Start(offset))?;
    let length = CHUNK.min(byte_len - offset) as usize;
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes)?;
    if offset == 0 && length as u64 == byte_len {
        let actual = sha256_hex(&bytes);
        ensure!(
            actual == hash,
            "staged object digest mismatch for {hash}: got {actual}"
        );
    }
    Ok(bytes)
}

/// One bounded round: observations and declarations share the fact budget
/// but use separate atomic frames and receipts, followed by at most one chunk.
/// An interruption at any point leaves unconfirmed work available for replay.
pub async fn send(
    j: &mut Journal,
    expected: &Identity,
    input: impl AsyncBufRead + Unpin,
    out: impl AsyncWrite + Unpin,
) -> Result<Progress> {
    send_at(j, expected, input, out, now_unix_ms()).await
}

/// Deterministic-clock variant of [`send`] for scheduled media retry testing.
pub async fn send_at(
    j: &mut Journal,
    expected: &Identity,
    mut input: impl AsyncBufRead + Unpin,
    out: impl AsyncWrite + Unpin,
    now_ms: i64,
) -> Result<Progress> {
    let (protocol, target): (String, Identity) = line(&mut input).await?;
    ensure!(
        protocol == PROTOCOL && &target == expected && j.account() == target.account,
        "wrong receiver protocol, account, archive or incarnation"
    );
    let (uid, inc) = (&expected.uid, &expected.incarnation);
    j.check_destination(uid, inc)?;
    let mut channel = Channel { input, out, target };
    let mut progress = Progress::default();
    let ranges = delivery::coverage_batch(j)?;
    let batch_lines =
        delivery::bounded_batch(j, 256 - ranges.sent.len(), MAX_BATCH - ranges.body.len())?;
    if !batch_lines.is_empty() {
        let mut sent_uids = Vec::with_capacity(batch_lines.len());
        let mut body = Vec::new();
        for line in &batch_lines {
            sent_uids.push(Fact::parse(line)?.uid);
            body.extend_from_slice(line);
            body.push(b'\n');
        }
        match channel
            .send(Operation::Facts { length: body.len() }, &body)
            .await?
        {
            Reply::Facts { receipt } => {
                ensure!(
                    receipt.accepted == sent_uids,
                    "incomplete or mismatched batch receipt"
                );
                delivery::confirm(j, uid, inc, &receipt)?;
                progress.facts = receipt.accepted.len();
            }
            Reply::FactConflict {
                uid: rejected_uid,
                code,
                message,
            } => {
                ensure!(
                    sent_uids.iter().any(|u| u == &rejected_uid),
                    "fact conflict refers to item outside sent batch"
                );
                let detail = sanitize_message(&message, "permanent fact conflict");
                j.check_destination(uid, inc)?;
                j.record_rejection(uid, inc, &rejected_uid, code.as_str(), &detail, true)?;
                progress.rejected_facts = 1;
            }
            Reply::TransientError { message } => {
                anyhow::bail!("transient receiver error: {message}");
            }
            _ => anyhow::bail!("missing fact receipt"),
        }
    }
    // A range describes the source scan, not completeness at the destination.
    // Never let its receipt close an observation (or the converse), even when
    // only the declaration changed or an earlier frame was rejected.
    if !ranges.sent.is_empty() {
        match channel
            .send(
                Operation::Facts {
                    length: ranges.body.len(),
                },
                &ranges.body,
            )
            .await?
        {
            Reply::Facts { receipt } => {
                ensure!(
                    receipt.archive == *uid
                        && receipt.incarnation == *inc
                        && receipt
                            .accepted
                            .iter()
                            .eq(ranges.sent.iter().map(|(_, id)| id)),
                    "coverage receipt differs from sent declarations"
                );
                j.finish_coverage(uid, inc, &ranges.sent, None)?;
                progress.coverage = ranges.sent.len();
            }
            Reply::FactConflict {
                uid: rejected,
                code,
                ..
            } => {
                j.finish_coverage(uid, inc, &ranges.sent, Some((&rejected, code.as_str())))?;
                progress.rejected_coverage = 1;
            }
            Reply::TransientError { message } => {
                anyhow::bail!("transient receiver error: {message}")
            }
            _ => anyhow::bail!("missing coverage receipt"),
        }
    }
    let Some(item) = j.next_upload_at(uid, inc, now_ms)? else {
        return Ok(progress);
    };
    let byte_len = item
        .measured_byte_len
        .context("no measured length for staged object")?;
    let hash = match item
        .object_sha256
        .as_deref()
        .context("missing content address")
        .and_then(|hash| {
            validate_hash(hash)?;
            ensure!(byte_len <= MAX_OBJECT, "object exceeds delivery limit");
            Ok(hash)
        }) {
        Ok(hash) => hash,
        Err(err) => {
            j.record_object_failure_at(uid, inc, &item.obligation_id, &err.to_string(), now_ms)?;
            progress.failed_objects = 1;
            return Ok(progress);
        }
    };
    let offer = || Offer {
        obligation: item.obligation_id.clone(),
        observation: item.observation_uid.clone(),
        slot: item.slot.clone(),
        hash: hash.to_string(),
        bytes: byte_len,
    };
    let mut reply = match channel.send(Operation::Probe { offer: offer() }, &[]).await {
        Ok(reply) => reply,
        Err(err) => {
            if !err.is::<TargetMismatch>() {
                if let Err(local) = j.diagnose_staged_obligation(&item, MAX_OBJECT) {
                    j.record_object_failure_at(
                        uid,
                        inc,
                        &item.obligation_id,
                        &local.to_string(),
                        now_ms,
                    )?;
                    progress.failed_objects = 1;
                    return Ok(progress);
                }
            }
            return Err(err);
        }
    };
    if let Reply::Progress { next } = reply {
        ensure!(next < byte_len, "invalid resume offset");
        let bytes = match read_staged_chunk(j, hash, byte_len, next) {
            Ok(bytes) => bytes,
            Err(local) => {
                j.record_object_failure_at(
                    uid,
                    inc,
                    &item.obligation_id,
                    &local.to_string(),
                    now_ms,
                )?;
                progress.failed_objects = 1;
                return Ok(progress);
            }
        };
        let length = bytes.len();
        reply = match channel
            .send(
                Operation::Chunk {
                    offer: offer(),
                    offset: next,
                    length,
                },
                &bytes,
            )
            .await
        {
            Ok(reply) => reply,
            Err(err) => {
                if !err.is::<TargetMismatch>() {
                    if let Err(local) = j.diagnose_staged_obligation(&item, MAX_OBJECT) {
                        j.record_object_failure_at(
                            uid,
                            inc,
                            &item.obligation_id,
                            &local.to_string(),
                            now_ms,
                        )?;
                        progress.failed_objects = 1;
                        return Ok(progress);
                    }
                }
                return Err(err);
            }
        };
        if let Reply::Progress { next: ack } = reply {
            ensure!(
                ack == next + length as u64 && ack < byte_len,
                "invalid chunk acknowledgment"
            );
            j.rotate_upload(uid, inc, &item.obligation_id, now_ms)?;
            progress.resumed_at = next;
            progress.sent_bytes = length as u64;
            return Ok(progress);
        }
        if matches!(reply, Reply::Verified { .. }) {
            progress.resumed_at = next;
            progress.sent_bytes = length as u64;
        }
    }
    match reply {
        Reply::Verified { offer: accepted } => {
            ensure!(offer() == accepted, "wrong object receipt");
            j.check_destination(uid, inc)?;
            j.ack_objects(
                uid,
                inc,
                crate::journal::ReceiptClass::ObjectVerified,
                &[item.obligation_id],
            )?;
            progress.verified = 1;
            Ok(progress)
        }
        Reply::UnownedPartial { offer: rejected } => {
            ensure!(offer() == rejected, "wrong partial rejection");
            j.record_object_failure_at(
                uid,
                inc,
                &item.obligation_id,
                "remote partial has no matching claim; inspect incoming file",
                now_ms,
            )?;
            progress.failed_objects = 1;
            Ok(progress)
        }
        Reply::OversizedPartial {
            offer: ref rejected,
        }
        | Reply::PartialReset {
            offer: ref rejected,
        } => {
            ensure!(&offer() == rejected, "wrong partial rejection");
            j.check_destination(uid, inc)?;
            // A failed final hash could come from the saved prefix or the sender.
            // Re-read local staging only on failure, not after every chunk.
            let message = if matches!(reply, Reply::OversizedPartial { .. }) {
                "remote partial longer than original; inspect incoming file".to_owned()
            } else {
                match j.diagnose_staged_obligation(&item, MAX_OBJECT) {
                    Ok(()) => "remote partial failed verification and was reset".to_owned(),
                    Err(local) => local.to_string(),
                }
            };
            j.record_object_failure_at(uid, inc, &item.obligation_id, &message, now_ms)?;
            progress.failed_objects = 1;
            Ok(progress)
        }
        Reply::RemoteObjectCorrupt {
            offer: rejected,
            message,
        } => {
            ensure!(offer() == rejected, "wrong remote object rejection");
            j.check_destination(uid, inc)?;
            j.record_object_failure_at(
                uid,
                inc,
                &item.obligation_id,
                &format!("remote existing object corrupt: {message}"),
                now_ms,
            )?;
            progress.failed_objects = 1;
            Ok(progress)
        }
        Reply::TransientError { message } => {
            anyhow::bail!("transient receiver error: {message}");
        }
        _ => anyhow::bail!("missing object receipt"),
    }
}

pub fn socket(root: &Path) -> std::path::PathBuf {
    root.join("delivery.sock")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn sqlite_readonly_append_returns_transient_error_without_rejection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
        let mut j = Journal::open(&tmp.path().join("j"), "demo", "mac")?;
        let uid = j
            .observe("one", "message", "m1", br#"{"text":"hi"}"#)?
            .unwrap();
        let target = a.identity().clone();

        a.db.execute_batch("PRAGMA query_only = ON;")?;
        let (client, server) = tokio::io::duplex(16 * 1024);
        let (cr, cw) = tokio::io::split(client);
        let (sr, sw) = tokio::io::split(server);
        let mut saw_transient = false;
        let receiver = receive(target.clone(), BufReader::new(sr), sw, |req| {
            let reply = apply(&mut a, req);
            if matches!(reply, Ok(Reply::TransientError { .. })) {
                saw_transient = true;
            }
            std::future::ready(reply)
        });
        let sender = send(&mut j, &target, BufReader::new(cr), cw);
        let (sent, recv) = tokio::join!(sender, receiver);
        recv?;
        assert!(saw_transient, "expected explicit transient_error reply");
        assert!(sent.is_err());
        assert!(j.rejected_items()?.is_empty());
        assert_eq!(j.unresolved_rejection_count()?, 0);
        assert_eq!(j.pending(10)?.len(), 1);
        assert_eq!(j.pending(10)?[0].uid, uid);

        a.db.execute_batch("PRAGMA query_only = OFF;")?;
        let (client, server) = tokio::io::duplex(16 * 1024);
        let (cr, cw) = tokio::io::split(client);
        let (sr, sw) = tokio::io::split(server);
        let receiver = receive(target.clone(), BufReader::new(sr), sw, |req| {
            std::future::ready(apply(&mut a, req))
        });
        let sender = send(&mut j, &target, BufReader::new(cr), cw);
        let (sent, recv) = tokio::join!(sender, receiver);
        recv?;
        assert_eq!(sent?.facts, 1);
        assert!(j.pending(10)?.is_empty());
        Ok(())
    }
}
