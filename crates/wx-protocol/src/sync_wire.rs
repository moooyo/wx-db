//! Collector/server sync wire protocol framing (`B` / `R` / `E` frames) and shared constants.
use std::{
    collections::HashMap,
    io::{BufRead, Read, Write},
};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::wire::{sha256_bytes, IngestRecord, IngestStats};

pub const MAX_STREAM_BLOB_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_STREAM_RECORD_BYTES: usize = 32 * 1024 * 1024;
/// Maximum allowed byte length of a single ingest-stream frame header line (`B ...`, `R ...`, `E`).
pub const MAX_STREAM_HEADER_LINE_BYTES: usize = 1024 * 1024;
/// Maximum total `R` records allowed in a single ingest-stream payload.
pub const MAX_STREAM_RECORDS: usize = 100_000;
/// Maximum total `B` blob frames allowed in a single ingest-stream payload.
pub const MAX_STREAM_BLOBS: usize = 100_000;

const INCREMENTAL_READ_INIT_CAP: usize = 64 * 1024;
const INCREMENTAL_READ_CHUNK: usize = 64 * 1024;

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

/// Error returned inside `anyhow::Error` when an ingest-stream frame or aggregate count exceeds
/// a configured wire safety bound (allowing HTTP handlers to map it to 413 Payload Too Large).
#[derive(Debug, Clone)]
pub struct StreamLimitExceeded(pub String);

impl std::fmt::Display for StreamLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StreamLimitExceeded {}

/// Parse an `ingest-stream` framed payload, verifying SHA-256 of every `B` blob and invoking
/// `on_blob(verified_sha, bytes)` for each blob. Returns all parsed `IngestRecord`s ONLY if the
/// terminating `E\n` marker was cleanly received.
pub fn parse_ingest_stream<R, F>(mut r: R, mut on_blob: F) -> Result<Vec<IngestRecord>>
where
    R: BufRead,
    F: FnMut(&str, &[u8]) -> Result<()>,
{
    let mut records: Vec<IngestRecord> = Vec::new();
    let mut blobs_seen: usize = 0;
    let mut line = String::new();
    let mut saw_end = false;

    loop {
        let n = read_bounded_line(&mut r, &mut line, MAX_STREAM_HEADER_LINE_BYTES)?;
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
            ensure!(line.ends_with('\n'), "incomplete ingest-stream B header");
            if blobs_seen >= MAX_STREAM_BLOBS {
                return Err(anyhow::Error::new(StreamLimitExceeded(format!(
                    "ingest-stream exceeds maximum blob count ({MAX_STREAM_BLOBS})"
                ))));
            }
            let mut parts = rest.split_whitespace();
            let sha = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("malformed B header: missing sha256"))?;
            let len: usize = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("malformed B header: missing length"))?
                .parse()
                .context("invalid B length")?;
            ensure!(parts.next().is_none(), "malformed B header: trailing tokens");
            ensure!(
                sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit()),
                "invalid blob sha256 header"
            );
            if len > MAX_STREAM_BLOB_BYTES {
                return Err(anyhow::Error::new(StreamLimitExceeded(format!(
                    "blob length {len} exceeds maximum stream limit ({MAX_STREAM_BLOB_BYTES})"
                ))));
            }
            let buf = read_exact_incremental(&mut r, len, "truncated blob payload")?;
            consume_trailing_newline(&mut r)?;
            let actual = sha256_bytes(&buf);
            ensure!(
                actual.eq_ignore_ascii_case(sha),
                "blob sha256 mismatch (header={sha}, actual={actual})"
            );
            on_blob(&actual, &buf)?;
            blobs_seen += 1;
        } else if let Some(rest) = trimmed.strip_prefix("R ") {
            ensure!(line.ends_with('\n'), "incomplete ingest-stream R header");
            if records.len() >= MAX_STREAM_RECORDS {
                return Err(anyhow::Error::new(StreamLimitExceeded(format!(
                    "ingest-stream exceeds maximum record count ({MAX_STREAM_RECORDS})"
                ))));
            }
            let len: usize = rest.trim().parse().context("invalid R length")?;
            if len > MAX_STREAM_RECORD_BYTES {
                return Err(anyhow::Error::new(StreamLimitExceeded(format!(
                    "record length {len} exceeds maximum stream limit ({MAX_STREAM_RECORD_BYTES})"
                ))));
            }
            let buf = read_exact_incremental(&mut r, len, "truncated record payload")?;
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

/// Read a single UTF-8 header line up to `max_bytes` bytes (inclusive of trailing `\n`) without
/// allowing unbounded memory allocation on malformed inputs lacking newlines.
fn read_bounded_line<R: BufRead>(r: &mut R, out: &mut String, max_bytes: usize) -> Result<usize> {
    out.clear();
    let mut raw = Vec::new();
    let n = r
        .by_ref()
        .take((max_bytes + 1) as u64)
        .read_until(b'\n', &mut raw)?;
    if n == 0 {
        return Ok(0);
    }
    if raw.len() > max_bytes {
        return Err(anyhow::Error::new(StreamLimitExceeded(format!(
            "ingest-stream header line exceeds maximum length ({max_bytes} bytes)"
        ))));
    }
    let s = std::str::from_utf8(&raw).context("ingest-stream header line is not valid UTF-8")?;
    out.push_str(s);
    Ok(n)
}

/// Read exactly `len` bytes incrementally using `take(len)` and a bounded initial `Vec` capacity
/// (`<= 64 KiB`), preventing upfront `vec![0u8; len]` OOM amplification on truncated streams.
fn read_exact_incremental<R: BufRead>(
    r: &mut R,
    len: usize,
    truncated_msg: &'static str,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len.min(INCREMENTAL_READ_INIT_CAP));
    let mut limited = r.by_ref().take(len as u64);
    let mut chunk = [0u8; INCREMENTAL_READ_CHUNK];
    loop {
        match limited.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context(truncated_msg),
        }
    }
    ensure!(out.len() == len, "{truncated_msg}");
    Ok(out)
}

fn consume_trailing_newline<R: BufRead>(r: &mut R) -> Result<()> {
    let mut nl = [0u8; 1];
    r.read_exact(&mut nl)
        .context("missing frame trailing newline")?;
    ensure!(nl[0] == b'\n', "expected '\\n' after frame payload");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn truncated_huge_blob_frame_fails_fast_without_preallocation_oom() {
        let sha = "a".repeat(64);
        let wire = format!("B {sha} {MAX_STREAM_BLOB_BYTES}\nshort-data");
        let err = parse_ingest_stream(Cursor::new(wire.as_bytes()), |_, _| Ok(()))
            .expect_err("truncated 256 MiB blob frame must fail fast");
        assert!(
            err.to_string().contains("truncated blob payload"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn truncated_huge_record_frame_fails_fast_without_preallocation_oom() {
        let wire = format!("R {MAX_STREAM_RECORD_BYTES}\n{{\"short\":1}}");
        let err = parse_ingest_stream(Cursor::new(wire.as_bytes()), |_, _| Ok(()))
            .expect_err("truncated 32 MiB record frame must fail fast");
        assert!(
            err.to_string().contains("truncated record payload"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn oversized_header_line_is_rejected_without_unbounded_read() {
        let mut wire = vec![b'X'; MAX_STREAM_HEADER_LINE_BYTES + 128];
        wire.push(b'\n');
        let err = parse_ingest_stream(Cursor::new(wire.as_slice()), |_, _| Ok(()))
            .expect_err("oversized header line must be rejected");
        assert!(
            err.downcast_ref::<StreamLimitExceeded>().is_some(),
            "expected StreamLimitExceeded, got: {err:#}"
        );
    }
}
