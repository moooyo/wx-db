//! Collector/server sync wire protocol framing (`B` / `R` / `E` frames) and shared constants.
use std::{
    collections::HashMap,
    io::{BufRead, Write},
};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::wire::{sha256_bytes, IngestRecord, IngestStats};

pub const MAX_STREAM_BLOB_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_STREAM_RECORD_BYTES: usize = 32 * 1024 * 1024;

/// Blobs strictly larger than 16 MiB automatically switch from single-shot `PUT` to resumable
/// chunked uploads (`POST /api/sync/uploads` -> `PATCH` -> `complete`).
pub const CHUNKED_UPLOAD_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024;
/// Default chunk size (8 MiB) for resumable large-blob uploads.
pub const UPLOAD_CHUNK_BYTES: usize = 8 * 1024 * 1024;
/// Maximum combined small-blob payload inlined directly inside `POST /api/sync/ingest-stream`.
pub const INLINE_STREAM_MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;

/// Report returned by `POST /api/sync/ingest-stream` and `POST /api/sync/batch`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IngestStreamReport {
    pub blobs_received: usize,
    pub records_received: usize,
    pub stats: IngestStats,
    pub indexed: usize,
}

/// Encode borrowed `(blobs, pre-serialized JSON records)` into the framed `wx-db ingest-stream`
/// wire format without cloning blob byte buffers.
pub fn write_ingest_stream_refs<W: Write>(
    mut w: W,
    blobs: &[(&str, &[u8])],
    records_json: &[Vec<u8>],
) -> Result<()> {
    for &(sha, bytes) in blobs {
        writeln!(w, "B {sha} {}", bytes.len())?;
        w.write_all(bytes)?;
        w.write_all(b"\n")?;
    }
    for json in records_json {
        writeln!(w, "R {}", json.len())?;
        w.write_all(json)?;
        w.write_all(b"\n")?;
    }
    w.write_all(b"E\n")?;
    w.flush()?;
    Ok(())
}

/// Encode `(blobs, pre-serialized JSON records)` into the framed `wx-db ingest-stream` wire format:
/// - `B <sha256> <len>\n<raw bytes>\n`
/// - `R <len>\n<json bytes>\n`
/// - `E\n` (mandatory atomic commit marker)
pub fn write_ingest_stream_raw<W: Write>(
    w: W,
    blobs: &HashMap<String, Vec<u8>>,
    records_json: &[Vec<u8>],
) -> Result<()> {
    let refs: Vec<(&str, &[u8])> = blobs
        .iter()
        .map(|(sha, bytes)| (sha.as_str(), bytes.as_slice()))
        .collect();
    write_ingest_stream_refs(w, &refs, records_json)
}

/// Convenience encoder for typed [`IngestRecord`] slices.
pub fn write_ingest_stream<W: Write>(
    w: W,
    blobs: &HashMap<String, Vec<u8>>,
    records: &[IngestRecord],
) -> Result<()> {
    let encoded: Vec<Vec<u8>> = records
        .iter()
        .map(serde_json::to_vec)
        .collect::<std::result::Result<_, _>>()?;
    write_ingest_stream_raw(w, blobs, &encoded)
}

/// Parse an `ingest-stream` framed payload, verifying SHA-256 of every `B` blob and invoking
/// `on_blob(verified_sha, bytes)` for each blob. Returns all parsed `IngestRecord`s ONLY if the
/// terminating `E\n` marker was cleanly received.
pub fn parse_ingest_stream<R, F>(mut r: R, mut on_blob: F) -> Result<Vec<IngestRecord>>
where
    R: BufRead,
    F: FnMut(&str, &[u8]) -> Result<()>,
{
    let mut records: Vec<IngestRecord> = Vec::new();
    let mut line = String::new();
    let mut saw_end = false;

    loop {
        line.clear();
        let n = r.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "E" {
            ensure!(line.ends_with('\n'), "incomplete ingest-stream end marker");
            saw_end = true;
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("B ") {
            let mut parts = rest.split_whitespace();
            let sha = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("malformed B header: missing sha256"))?;
            let len: usize = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("malformed B header: missing length"))?
                .parse()
                .context("invalid B length")?;
            ensure!(
                sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit()),
                "invalid blob sha256 header"
            );
            ensure!(
                len <= MAX_STREAM_BLOB_BYTES,
                "blob length {len} exceeds maximum stream limit"
            );
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).context("truncated blob payload")?;
            consume_trailing_newline(&mut r)?;
            let actual = sha256_bytes(&buf);
            ensure!(
                actual.eq_ignore_ascii_case(sha),
                "blob sha256 mismatch (header={sha}, actual={actual})"
            );
            on_blob(&actual, &buf)?;
        } else if let Some(rest) = trimmed.strip_prefix("R ") {
            let len: usize = rest.trim().parse().context("invalid R length")?;
            ensure!(
                len <= MAX_STREAM_RECORD_BYTES,
                "record length {len} exceeds maximum stream limit"
            );
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).context("truncated record payload")?;
            consume_trailing_newline(&mut r)?;
            let rec: IngestRecord =
                serde_json::from_slice(&buf).context("invalid IngestRecord JSON in stream")?;
            records.push(rec);
        } else {
            bail!("unexpected ingest-stream frame header: {trimmed:?}");
        }
    }

    ensure!(
        saw_end,
        "ingest-stream ended prematurely without terminating E marker (refusing partial commit)"
    );

    Ok(records)
}

fn consume_trailing_newline<R: BufRead>(r: &mut R) -> Result<()> {
    let mut nl = [0u8; 1];
    r.read_exact(&mut nl)
        .context("missing frame trailing newline")?;
    ensure!(nl[0] == b'\n', "expected '\\n' after frame payload");
    Ok(())
}
