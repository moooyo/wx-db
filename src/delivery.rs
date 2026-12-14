//! Bounded, owner-operated JSONL delivery. The transport never chooses source paths.
use crate::{archive::Receipt, journal::Journal, Archive, Fact};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Read, Write};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRow {
    pub source_namespace: Option<String>,
    pub source_schema_version: Option<String>,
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
        for name in [&r.generation, &r.stream, &r.record] {
            crate::archive::validate_name(name)?;
        }
        ensure!(r.payload.is_object(), "expected object payload");
        crate::vault::validate_payload(&r.stream, &r.payload)?;
        let payload = serde_json::to_vec(&r.payload)?;
        ensure!(
            r.source_namespace.is_some() == r.source_schema_version.is_some(),
            "incomplete source binding"
        );
        if j.observe_source(
            r.source_namespace.as_deref().unwrap_or("default"),
            r.source_schema_version.as_deref().unwrap_or("v1"),
            &r.generation,
            &r.stream,
            &r.record,
            &payload,
        )?
        .is_some()
        {
            n += 1;
        }
    }
    Ok(n)
}
/// Recreate the exact same envelope on retries. Transport counters are deliberately excluded.
pub fn batch(j: &Journal) -> Result<Vec<Vec<u8>>> {
    bounded_batch(j, 256, 16 * 1024 * 1024)
}

pub(crate) fn bounded_batch(j: &Journal, count: usize, bytes: usize) -> Result<Vec<Vec<u8>>> {
    let mut lines = vec![];
    let mut used = 0;
    for item in j.pending_bounded(count, bytes)? {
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
        let raw = serde_json::to_vec(&crate::provenance::Envelope {
            fact: &f,
            source_namespace: &item.source_namespace,
            source_schema_version: &item.source_schema_version,
            producer_seq: Some(item.producer_seq),
            prior_uid: item.prior_uid.as_deref(),
        })?;
        Fact::parse(&raw)?;
        used += raw.len() + 1;
        if used > bytes {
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
    j.check_destination(destination, incarnation)?;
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

/// An inventory is explicitly scoped. A partial or failed range cannot advance its cursor.
pub fn inventory(j: &mut Journal, raw: &[u8]) -> Result<crate::journal::InventoryOutcome> {
    use crate::journal::{InventoryScan, SourceRecordInput};
    let mut input: serde_json::Value = serde_json::from_slice(raw)?;
    let records = input.get_mut("records").context("missing records")?.take();
    input["records"] = serde_json::json!([]);
    let mut scan: InventoryScan = serde_json::from_value(input)?;
    let mut keys = std::collections::BTreeSet::new();
    for row in records.as_array().context("records must be an array")? {
        let key = row["local_key"].as_str().context("missing local_key")?;
        crate::archive::validate_name(key)?;
        ensure!(keys.insert(key), "duplicate inventory key");
        ensure!(row["payload"].is_object(), "expected object payload");
        crate::vault::validate_payload(&scan.relation, &row["payload"])?;
        let bytes = serde_json::to_vec(&row["payload"])?;
        ensure!(bytes.len() <= 4 * 1024 * 1024, "row exceeds size budget");
        scan.records.push(SourceRecordInput {
            local_key: key.into(),
            payload: bytes,
        });
    }
    for name in [
        &scan.generation,
        &scan.relation,
        &scan.range_start,
        &scan.range_end,
        &scan.policy_version,
    ] {
        crate::archive::validate_name(name)?;
    }
    j.ingest_inventory(&scan)
}
/// Serialize the same immutable envelope for manual exports and automatic retries.
fn write_range(
    j: &Journal,
    r: &crate::journal::CoverageRange,
    mut out: impl Write,
) -> Result<String> {
    let (record, uid) = j.coverage_identity(r);
    let f = Fact {
        uid,
        account: j.account().into(),
        producer: j.producer().into(),
        stream: "coverage".into(),
        generation: r.generation.clone(),
        record,
        version: r.range_id,
        observed: r.recorded_at_ms,
        payload: serde_json::json!({"relation":r.relation,"start":r.range_start,"end":r.range_end,"state":r.state,"scanned":r.scanned_count,"policy":r.policy_version}),
    };
    serde_json::to_writer(
        &mut out,
        &crate::provenance::Envelope {
            fact: &f,
            source_namespace: &r.source_namespace,
            source_schema_version: &r.source_schema_version,
            producer_seq: None,
            prior_uid: None,
        },
    )?;
    out.write_all(b"\n")?;
    Ok(f.uid)
}

/// A declaration frame cannot starve ordinary facts. Identifiers are bounded
/// at capture, and no free-form diagnostics or source row bytes are exported.
#[derive(Default)]
pub(crate) struct RangeBatch {
    pub sent: Vec<(i64, String)>,
    pub body: Vec<u8>,
}

pub(crate) fn coverage_batch(j: &Journal) -> Result<RangeBatch> {
    let mut batch = RangeBatch::default();
    for r in j.pending_coverage(64)? {
        let uid = write_range(j, &r, &mut batch.body)?;
        batch.sent.push((r.range_id, uid));
    }
    ensure!(
        batch.body.len() <= 1024 * 1024,
        "coverage frame exceeds budget"
    );
    Ok(batch)
}

/// Manual export does not acknowledge a range, message or object.
pub fn write_coverage(j: &Journal, mut out: impl Write) -> Result<()> {
    for r in j.coverage_ranges(None)? {
        write_range(j, &r, &mut out)?;
    }
    out.flush()?;
    Ok(())
}
