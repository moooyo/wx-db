//! Owner-operated delivery over a trusted, ordered duplex channel. No remote paths on the wire.
use crate::{
    archive::{Identity, Receipt},
    delivery,
    journal::{
        schema::{now_unix_ms, sha256_hex},
        Journal,
    },
    model::{validate_hash, Claim},
    recovery::{transfer, Object},
    Archive, Fact,
};
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const CHUNK: u64 = 4 * 1024 * 1024;
const MAX_BATCH: usize = 16 * 1024 * 1024;
const MAX_HEADER: u64 = 1024 * 1024;
const MAX_OBJECT: u64 = 2 * 1024 * 1024 * 1024;
const PROTOCOL: &str = "wx-delivery-1";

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
#[derive(Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Reply {
    Facts { receipt: Receipt },
    Progress { next: u64 },
    Verified { offer: Offer },
}
impl Reply {
    pub fn published_object(&self) -> bool {
        matches!(self, Self::Verified { .. })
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

pub fn apply(a: &mut Archive, request: Request) -> Result<Reply> {
    ensure!(
        a.identity() == &request.header.target,
        "destination changed"
    );
    match request.header.operation {
        Operation::Facts { .. } => Ok(Reply::Facts {
            receipt: delivery::receive(a, request.body.as_slice())?,
        }),
        Operation::Probe { offer } => upload(a, offer, None),
        Operation::Chunk { offer, offset, .. } => upload(a, offer, Some((offset, &request.body))),
    }
}

fn upload(a: &mut Archive, offer: Offer, chunk: Option<(u64, &[u8])>) -> Result<Reply> {
    validate_hash(&offer.hash)?;
    crate::archive::validate_name(&offer.obligation)?;
    ensure!(offer.bytes <= MAX_OBJECT, "object exceeds delivery limit");
    let fact = Fact::parse(
        &a.raw(&offer.observation)?
            .context("attachment observation not received")?,
    )?;
    ensure!(
        matches!(Claim::parse(&fact)?, Claim::Attachment(d) if d.hash==offer.hash && d.slot==offer.slot),
        "attachment binding mismatch"
    );
    let expected = Object {
        hash: offer.hash.clone(),
        bytes: offer.bytes,
    };
    let dir = a.root.join("incoming");
    ensure!(!dir.is_symlink(), "unexpected incoming link");
    let path = dir.join(format!("{}.part", offer.hash));
    ensure!(!path.is_symlink(), "unexpected partial link");
    let verified = || Reply::Verified {
        offer: offer.clone(),
    };
    let exists: bool = a.db.query_row(
        "SELECT EXISTS(SELECT 1 FROM objects WHERE hash=?)",
        [&offer.hash],
        |r| r.get(0),
    )?;
    if exists {
        ensure!(
            transfer(a.object(&offer.hash)?, std::io::sink())? == expected,
            "existing original failed verification"
        );
        if path.try_exists()? {
            fs::remove_file(&path)?;
        }
        return Ok(verified());
    }
    fs::create_dir_all(&dir)?;
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(&path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "unexpected partial file type");
    let mut next = metadata.len();
    ensure!(next <= offer.bytes, "partial longer than original");
    if let Some((offset, data)) = chunk {
        ensure!(
            offset == next
                && !data.is_empty()
                && data.len() as u64 <= CHUNK.min(offer.bytes - next),
            "unexpected object offset or length"
        );
        file.write_all(data)?;
        next += data.len() as u64;
        file.sync_all()?;
        File::open(&dir)?.sync_all()?;
        File::open(&a.root)?.sync_all()?;
    }
    if next < offer.bytes {
        return Ok(Reply::Progress { next });
    }
    file.rewind()?;
    // A broken prefix must not poison all future retries. Keep the producer copy pending.
    if transfer(&mut file, std::io::sink())? != expected {
        file.set_len(0)?;
        file.sync_all()?;
        anyhow::bail!("original verification failed; partial reset")
    }
    drop(file);
    a.publish_verified(&path, expected)?;
    Ok(verified())
}

#[derive(Default, Debug, Serialize)]
pub struct Progress {
    pub facts: usize,
    pub verified: usize,
    pub sent_bytes: u64,
    pub resumed_at: u64,
    pub failed_objects: usize,
}
impl Progress {
    pub fn idle(&self) -> bool {
        self.facts == 0 && self.verified == 0 && self.sent_bytes == 0 && self.failed_objects == 0
    }
}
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
        ensure!(target == self.target, "unexpected receipt target");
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

/// One bounded round: a fact batch first, then at most one media chunk.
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
    let mut body = Vec::new();
    delivery::write_batch(j, &mut body)?;
    if !body.is_empty() {
        let Reply::Facts { receipt } = channel
            .send(Operation::Facts { length: body.len() }, &body)
            .await?
        else {
            anyhow::bail!("missing fact receipt")
        };
        ensure!(
            receipt.accepted.len() == body.iter().filter(|b| **b == b'\n').count(),
            "incomplete batch receipt"
        );
        delivery::confirm(j, uid, inc, &receipt)?;
        progress.facts = receipt.accepted.len();
    }
    let Some(item) = j.next_upload_at(uid, inc, now_ms)? else {
        return Ok(progress);
    };
    let hash = match item
        .object_sha256
        .as_deref()
        .context("missing content address")
        .and_then(|hash| {
            validate_hash(hash)?;
            ensure!(item.byte_len <= MAX_OBJECT, "object exceeds delivery limit");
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
        bytes: item.byte_len,
    };
    let mut reply = match channel.send(Operation::Probe { offer: offer() }, &[]).await {
        Ok(reply) => reply,
        Err(err) => {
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
            return Err(err);
        }
    };
    if let Reply::Progress { next } = reply {
        ensure!(next < item.byte_len, "invalid resume offset");
        let bytes = match read_staged_chunk(j, hash, item.byte_len, next) {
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
                return Err(err);
            }
        };
        progress.resumed_at = next;
        progress.sent_bytes = length as u64;
        if let Reply::Progress { next: ack } = reply {
            ensure!(
                ack == next + length as u64 && ack < item.byte_len,
                "invalid chunk acknowledgment"
            );
            return Ok(progress);
        }
    }
    let Reply::Verified { offer: accepted } = reply else {
        anyhow::bail!("missing object receipt")
    };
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

pub fn socket(root: &Path) -> std::path::PathBuf {
    root.join("delivery.sock")
}
