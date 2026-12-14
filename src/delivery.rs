//! Bounded, owner-operated JSONL delivery. The transport never chooses source paths.
use crate::{archive::Receipt, journal::Journal, Archive, Fact};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Read, Write};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRow {
    pub generation: String,
    pub stream: String,
    pub record: String,
    pub payload: serde_json::Value,
}

/// Snapshot rows have no event identity until the producer observes a transition.
pub fn capture(j: &mut Journal, mut input: impl BufRead) -> Result<usize> {
    let mut n = 0;
    loop {
        let mut raw = vec![];
        if (&mut input)
            .take(4 * 1024 * 1024 + 1)
            .read_until(b'\n', &mut raw)?
            == 0
        {
            break;
        }
        ensure!(raw.len() <= 4 * 1024 * 1024, "row exceeds budget");
        let r: SourceRow = serde_json::from_slice(&raw)?;
        ensure!(r.payload.is_object(), "expected object payload");
        let payload = serde_json::to_vec(&r.payload)?;
        if j.observe(&r.generation, &r.stream, &r.record, &payload)?
            .is_some()
        {
            n += 1;
        }
    }
    Ok(n)
}
/// Recreate the exact same envelope on retries. Transport counters are deliberately excluded.
pub fn batch(j: &Journal) -> Result<Vec<Vec<u8>>> {
    let mut lines = vec![];
    let mut used = 0;
    for item in j.pending(256)? {
        let f = Fact {
            account: item.account,
            producer: item.producer,
            uid: item.uid,
            stream: item.relation,
            generation: item.generation,
            record: item.local_key,
            version: item.record_seq,
            observed: item.observed_at_ms,
            payload: serde_json::from_slice(&item.payload)?,
        };
        let raw = serde_json::to_vec(&f)?;
        Fact::parse(&raw)?;
        used += raw.len() + 1;
        if used > 16 * 1024 * 1024 {
            break;
        }
        lines.push(raw);
    }
    Ok(lines)
}
pub fn write_batch(j: &Journal, mut out: impl Write) -> Result<()> {
    for line in batch(j)? {
        out.write_all(&line)?;
        out.write_all(b"\n")?;
    }
    out.flush()?;
    Ok(())
}
/// One bounded, atomic batch, not an unbounded multi-batch import.
pub fn receive(a: &mut Archive, input: impl Read) -> Result<Receipt> {
    let mut bytes = vec![];
    input.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 16 * 1024 * 1024 && bytes.last() == Some(&b'\n'),
        "invalid or incomplete delivery"
    );
    let lines = bytes
        .split(|&b| b == b'\n')
        .filter(|s| !s.is_empty())
        .map(|b| b.to_vec())
        .collect::<Vec<_>>();
    ensure!(
        !lines.is_empty() && lines.len() <= 256,
        "invalid batch count"
    );
    a.append(&lines)
}
/// Only the trusted receiver's receipt for the intended destination may close this batch.
pub fn confirm(
    j: &mut Journal,
    destination: &str,
    incarnation: &str,
    receipt: &Receipt,
) -> Result<()> {
    ensure!(
        destination == receipt.archive && incarnation == receipt.incarnation,
        "receipt for another archive or incarnation"
    );
    let pending = batch(j)?;
    ensure!(
        !receipt.accepted.is_empty() && receipt.accepted.len() <= pending.len(),
        "not a pending batch"
    );
    for (i, id) in receipt.accepted.iter().enumerate() {
        let f = Fact::parse(pending.get(i).context("missing pending item")?)?;
        ensure!(&f.uid == id, "receipt differs from pending prefix");
    }
    j.ack(destination, incarnation, &receipt.accepted)?;
    Ok(())
}
