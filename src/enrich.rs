//! Decoupled, resumable optional OCR and Whisper speech transcription runner (`wx-db enrich`).
//!
//! Invokes a user-configured local CLI command (`--cmd`) or local HTTP endpoint (`--endpoint`).
//! No AI model or GPU runtime is compiled into `wx-db`.
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::{db::ArchiveDb, objects, search};

#[derive(Debug, Clone)]
pub struct EnrichOptions {
    pub kind: String, // "ocr" | "transcript"
    pub cmd: Option<String>,
    pub endpoint: Option<String>,
    pub model: String,
    pub since: Option<i64>,
    pub room: Option<String>,
    pub limit: usize,
    pub force: bool,
    pub min_bytes: u64,
    pub concurrency: usize,
    /// Skip enqueuing `index_dirty` and running Tantivy `sync_dirty` during bulk backfill
    /// (run `wx-db rebuild` once afterwards to index all enriched blobs in one pass).
    pub no_index: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct EnrichReport {
    pub scanned: usize,
    pub enriched: usize,
    pub skipped_empty: usize,
    pub failed: usize,
    pub messages_reindexed: usize,
}

#[derive(Debug, Deserialize)]
struct EngineOutput {
    #[serde(default)]
    text: String,
    #[serde(default)]
    segments: Option<serde_json::Value>,
    // Also accept whisper.cpp `--output-json` shape (`transcription: [{offsets:{from,to}, text}]`).
    #[serde(default)]
    transcription: Option<Vec<WhisperSegment>>,
}

#[derive(Debug, Deserialize)]
struct WhisperSegment {
    offsets: WhisperOffsets,
    text: String,
}

#[derive(Debug, Deserialize)]
struct WhisperOffsets {
    from: i64,
    to: i64,
}

const COMMIT_BATCH_SIZE: usize = 16;

enum WorkerResult {
    MissingFile,
    DecodeErr(String),
    EngineOk(String, Option<String>),
    EngineErr(String),
}

type CompletedWork = (String, String, WorkerResult);

/// Run enrichment without holding `write.lock` during candidate scan or AI inference.
///
/// 1. Scans candidates via `ArchiveDb::open_readonly` (zero write lock).
/// 2. Decodes SILK/HEVC and invokes Whisper/OCR HTTP or CLI concurrently (zero write lock).
/// 3. Briefly acquires `ArchiveDb::open` only to commit completed batches (merging fresh
///    `local_state` so concurrent OCR & voice workers never clobber each other), then releases
///    `write.lock` immediately so live `ingest` / `ingest-stream` is never blocked by inference.
pub async fn run_enrich_lock_free(root: &Path, opts: &EnrichOptions) -> Result<EnrichReport> {
    validate_options(opts)?;
    let candidates = {
        let ro = ArchiveDb::open_readonly(root)?;
        select_candidates(&ro, opts)?
    };

    let mut report = EnrichReport {
        scanned: candidates.len(),
        ..Default::default()
    };
    if candidates.is_empty() {
        return Ok(report);
    }

    let mut join_set = spawn_enrich_workers(candidates, opts)?;
    let mut pending_commit: Vec<CompletedWork> = Vec::with_capacity(COMMIT_BATCH_SIZE);

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(item) => {
                pending_commit.push(item);
                if pending_commit.len() >= COMMIT_BATCH_SIZE {
                    let batch = std::mem::take(&mut pending_commit);
                    let mut db = ArchiveDb::open(root)?;
                    commit_enrich_batch(&mut db, opts, batch, &mut report)?;
                }
            }
            Err(_) => {
                report.failed += 1;
            }
        }
    }

    if !pending_commit.is_empty() {
        let mut db = ArchiveDb::open(root)?;
        commit_enrich_batch(&mut db, opts, pending_commit, &mut report)?;
    }

    Ok(report)
}

pub async fn run_enrich(db: &mut ArchiveDb, opts: &EnrichOptions) -> Result<EnrichReport> {
    validate_options(opts)?;
    let candidates = select_candidates(db, opts)?;
    let mut report = EnrichReport {
        scanned: candidates.len(),
        ..Default::default()
    };
    if candidates.is_empty() {
        return Ok(report);
    }

    let mut join_set = spawn_enrich_workers(candidates, opts)?;
    let mut completed: Vec<CompletedWork> = Vec::with_capacity(report.scanned);
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(item) => completed.push(item),
            Err(_) => report.failed += 1,
        }
    }
    commit_enrich_batch(db, opts, completed, &mut report)?;
    Ok(report)
}

fn validate_options(opts: &EnrichOptions) -> Result<()> {
    ensure!(
        matches!(opts.kind.as_str(), "ocr" | "transcript"),
        "--kind must be 'ocr' or 'transcript'"
    );
    ensure!(
        opts.cmd.is_some() || opts.endpoint.is_some(),
        "specify either --cmd <command-template-with-{{file}}> or --endpoint <http-url>"
    );
    Ok(())
}

fn select_candidates(db: &ArchiveDb, opts: &EnrichOptions) -> Result<Vec<(String, PathBuf)>> {
    let role_filter = if opts.kind == "ocr" { "image" } else { "voice" };
    let null_col = if opts.kind == "ocr" {
        "b.ocr_text"
    } else {
        "b.transcript_text"
    };
    let has_attempts_table: bool = db.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'enrich_attempts')",
        [],
        |r| r.get(0),
    )?;

    let shas: Vec<String> = if opts.since.is_none() && opts.room.is_none() {
        // Fast path: scan `message_attachments` in reverse PK (`message_id DESC`) order and probe
        // `blobs` by PK without touching the multi-million-row `messages` table or sorting all
        // un-enriched blobs.
        let mut sql = "SELECT ma.blob_sha256
             FROM message_attachments ma
             CROSS JOIN blobs b ON b.sha256 = ma.blob_sha256
             WHERE ma.role = ?2
               AND ma.blob_sha256 IS NOT NULL
               AND b.status = 'present'
               AND b.bytes >= ?1"
            .to_string();
        if !opts.force {
            sql.push_str(&format!(" AND {null_col} IS NULL"));
            if has_attempts_table {
                sql.push_str(
                    " AND NOT EXISTS (SELECT 1 FROM enrich_attempts ea \
                       WHERE ea.kind = ?3 AND ea.blob_sha256 = b.sha256)",
                );
            }
        }
        sql.push_str(" ORDER BY ma.message_id DESC");

        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = if !opts.force && has_attempts_table {
            stmt.query(rusqlite::params![
                opts.min_bytes as i64,
                role_filter,
                opts.kind
            ])?
        } else {
            stmt.query(rusqlite::params![opts.min_bytes as i64, role_filter])?
        };
        let mut seen = HashSet::with_capacity(opts.limit.min(1024));
        let mut out = Vec::with_capacity(opts.limit.min(1024));
        while let Some(r) = rows.next()? {
            let sha: String = r.get(0)?;
            if !seen.insert(sha.clone()) {
                continue;
            }
            out.push(sha);
            if out.len() >= opts.limit {
                break;
            }
        }
        out
    } else {
        let mut sql = "SELECT b.sha256
             FROM blobs b
             JOIN message_attachments ma ON ma.blob_sha256 = b.sha256
             JOIN messages m ON m.id = ma.message_id
             WHERE b.status = 'present'
               AND b.bytes >= ?1
               AND ma.role = ?2
               AND (?3 = 0 OR m.sent_ts >= ?3)
               AND (?4 = '' OR m.room_id = ?4)"
            .to_string();
        if !opts.force {
            sql.push_str(&format!(" AND {null_col} IS NULL"));
            if has_attempts_table {
                sql.push_str(
                    " AND NOT EXISTS (SELECT 1 FROM enrich_attempts ea \
                       WHERE ea.kind = ?5 AND ea.blob_sha256 = b.sha256)",
                );
            }
        }
        sql.push_str(" GROUP BY b.sha256 ORDER BY MAX(m.sent_ts) DESC");

        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = if !opts.force && has_attempts_table {
            stmt.query(rusqlite::params![
                opts.min_bytes as i64,
                role_filter,
                opts.since.unwrap_or(0),
                opts.room.as_deref().unwrap_or(""),
                opts.kind,
            ])?
        } else {
            stmt.query(rusqlite::params![
                opts.min_bytes as i64,
                role_filter,
                opts.since.unwrap_or(0),
                opts.room.as_deref().unwrap_or(""),
            ])?
        };
        let mut out = Vec::with_capacity(opts.limit.min(1024));
        while let Some(r) = rows.next()? {
            let sha: String = r.get(0)?;
            out.push(sha);
            if out.len() >= opts.limit {
                break;
            }
        }
        out
    };

    let mut resolved = Vec::with_capacity(shas.len());
    for sha in shas {
        let path = objects::object_path(db.paths(), &sha)?;
        resolved.push((sha, path));
    }
    Ok(resolved)
}

fn spawn_enrich_workers(
    candidates: Vec<(String, PathBuf)>,
    opts: &EnrichOptions,
) -> Result<JoinSet<CompletedWork>> {
    let concurrency = opts.concurrency.clamp(1, 32);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .pool_max_idle_per_host(concurrency.max(8))
        .build()?;

    let sem = Arc::new(Semaphore::new(concurrency));
    let mut join_set: JoinSet<CompletedWork> = JoinSet::new();

    for (sha, path) in candidates {
        let attempt_key = format!("{}:{sha}", opts.kind);
        let sem_clone = Arc::clone(&sem);
        let client_clone = client.clone();
        let kind = opts.kind.clone();
        let cmd_tpl = opts.cmd.clone();
        let endpoint = opts.endpoint.clone();

        join_set.spawn(async move {
            let _permit = sem_clone
                .acquire_owned()
                .await
                .expect("enrich semaphore closed");

            if !path.is_file() {
                return (sha, attempt_key, WorkerResult::MissingFile);
            }

            // Normalize WeChat-specific formats on a blocking worker thread so CPU decoding
            // runs in parallel without blocking the async HTTP runtime:
            // - `transcript`: SILK v3 -> temporary 16 kHz mono WAV
            // - `ocr`: raw Annex-B HEVC (WXGF) / HEIC -> temporary PNG
            let decode_path = path.clone();
            let decode_kind = kind.clone();
            let prepared = tokio::task::spawn_blocking(
                move || -> std::result::Result<(PathBuf, Option<tempfile::NamedTempFile>), String> {
                    if decode_kind == "transcript" && is_silk_file(&decode_path) {
                        match decode_silk_to_wav16k(&decode_path) {
                            Ok(tmp) => {
                                let p = tmp.path().to_path_buf();
                                Ok((p, Some(tmp)))
                            }
                            Err(err) => Err(format!("err:silk-decode:{err}")),
                        }
                    } else if decode_kind == "transcript"
                        && crate::media::is_opus_raw_v1_file(&decode_path)
                    {
                        match decode_opus_raw_v1_to_wav16k(&decode_path) {
                            Ok(tmp) => {
                                let p = tmp.path().to_path_buf();
                                Ok((p, Some(tmp)))
                            }
                            Err(err) => Err(format!("err:opus-raw-decode:{err}")),
                        }
                    } else if decode_kind == "ocr" && is_hevc_or_heic(&decode_path) {
                        // Reuse already-generated WebP derivative if present (zero temp PNG write!).
                        let cached_webp = decode_path
                            .parent()
                            .and_then(|p| p.parent())
                            .and_then(|p| p.parent())
                            .and_then(|root| {
                                let name = decode_path.file_name()?.to_str()?;
                                if name.len() < 2 {
                                    return None;
                                }
                                let cand = root
                                    .join("views/derivatives")
                                    .join(&name[..2])
                                    .join(format!("{name}.webp"));
                                cand.is_file().then_some(cand)
                            });
                        if let Some(webp) = cached_webp {
                            Ok((webp, None))
                        } else {
                            match decode_image_to_png(&decode_path) {
                                Ok(tmp) => {
                                    let p = tmp.path().to_path_buf();
                                    Ok((p, Some(tmp)))
                                }
                                Err(err) => Err(format!("err:img-decode:{err}")),
                            }
                        }
                    } else {
                        Ok((decode_path, None))
                    }
                },
            )
            .await;

            let (effective_path, _tmp_guard) = match prepared {
                Ok(Ok(pair)) => pair,
                Ok(Err(msg)) => return (sha, attempt_key, WorkerResult::DecodeErr(msg)),
                Err(err) => {
                    return (
                        sha,
                        attempt_key,
                        WorkerResult::DecodeErr(format!("err:decode-join:{err}")),
                    );
                }
            };

            let res = if let Some(tpl) = cmd_tpl {
                let p = effective_path.clone();
                match tokio::task::spawn_blocking(move || invoke_cli(&tpl, &p)).await {
                    Ok(r) => r,
                    Err(e) => Err(anyhow::anyhow!("cli task panicked: {e}")),
                }
            } else if let Some(ep) = endpoint {
                invoke_http(&client_clone, &ep, &effective_path).await
            } else {
                Err(anyhow::anyhow!("no engine configured"))
            };

            let outcome = match res {
                Ok((text, segments_json)) => WorkerResult::EngineOk(text, segments_json),
                Err(err) => WorkerResult::EngineErr(format!("err:{err}")),
            };
            (sha, attempt_key, outcome)
        });
    }

    Ok(join_set)
}

fn commit_enrich_batch(
    db: &mut ArchiveDb,
    opts: &EnrichOptions,
    batch: Vec<CompletedWork>,
    report: &mut EnrichReport,
) -> Result<()> {
    let mut db_updates: Vec<crate::db::BlobEnrichBatchItem> = Vec::with_capacity(batch.len());
    let mut non_ok_attempts: Vec<(String, String)> = Vec::new();

    for (sha, _attempt_key, outcome) in batch {
        match outcome {
            WorkerResult::MissingFile => {
                report.failed += 1;
            }
            WorkerResult::DecodeErr(msg) | WorkerResult::EngineErr(msg) => {
                non_ok_attempts.push((sha, msg));
                report.failed += 1;
            }
            WorkerResult::EngineOk(text, segments_json) => {
                let clean = text.trim();
                if clean.is_empty() {
                    non_ok_attempts.push((sha, "empty".into()));
                    report.skipped_empty += 1;
                    continue;
                }
                if opts.kind == "ocr" {
                    db_updates.push(crate::db::BlobEnrichBatchItem {
                        sha256: sha,
                        ocr_text: Some(clean.to_string()),
                        transcript_text: None,
                        transcript_segments_json: None,
                    });
                } else {
                    db_updates.push(crate::db::BlobEnrichBatchItem {
                        sha256: sha,
                        ocr_text: None,
                        transcript_text: Some(clean.to_string()),
                        transcript_segments_json: segments_json,
                    });
                }
                report.enriched += 1;
            }
        }
    }

    if !db_updates.is_empty() || !non_ok_attempts.is_empty() {
        let affected = db.commit_enrich_batch_opts(
            &db_updates,
            &opts.kind,
            &non_ok_attempts,
            Some(&opts.model),
            !opts.no_index,
        )?;
        report.messages_reindexed += affected;
    }

    if !opts.no_index && !db_updates.is_empty() {
        let _ = search::sync_dirty(db)?;
    }
    Ok(())
}

fn invoke_cli(template: &str, file_path: &Path) -> Result<(String, Option<String>)> {
    let file_str = file_path.to_string_lossy();
    let parts: Vec<String> = template
        .split_whitespace()
        .map(|tok| tok.replace("{file}", &file_str))
        .collect();
    ensure!(!parts.is_empty(), "empty --cmd template");
    let mut cmd = Command::new(&parts[0]);
    for arg in &parts[1..] {
        cmd.arg(arg);
    }
    if !template.contains("{file}") {
        cmd.arg(file_path);
    }
    let out = cmd
        .output()
        .with_context(|| format!("failed to execute {}", parts[0]))?;
    ensure!(
        out.status.success(),
        "enrich command exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    parse_engine_payload(&out.stdout)
}

async fn invoke_http(
    client: &reqwest::Client,
    endpoint: &str,
    file_path: &Path,
) -> Result<(String, Option<String>)> {
    let bytes = fs::read(file_path)?;
    let resp = client
        .post(endpoint)
        .header("content-type", "application/octet-stream")
        .body(bytes)
        .send()
        .await
        .context("enrich HTTP request failed")?;
    ensure!(
        resp.status().is_success(),
        "enrich endpoint returned HTTP {}",
        resp.status()
    );
    let body = resp.bytes().await?;
    parse_engine_payload(&body)
}

fn parse_engine_payload(raw: &[u8]) -> Result<(String, Option<String>)> {
    if let Ok(parsed) = serde_json::from_slice::<EngineOutput>(raw) {
        if let Some(segs) = parsed.transcription {
            let mut full = Vec::with_capacity(segs.len());
            let mut norm = Vec::with_capacity(segs.len());
            for s in segs {
                let t = s.text.trim();
                if !t.is_empty() {
                    full.push(t.to_string());
                    norm.push(serde_json::json!({
                        "start_ms": s.offsets.from,
                        "end_ms": s.offsets.to,
                        "text": t,
                    }));
                }
            }
            return Ok((full.join(" "), Some(serde_json::to_string(&norm)?)));
        }
        let seg_str = parsed
            .segments
            .map(|v| serde_json::to_string(&v))
            .transpose()?;
        return Ok((parsed.text, seg_str));
    }
    Ok((String::from_utf8_lossy(raw).into_owned(), None))
}

fn is_silk_file(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 16];
    let Ok(n) = std::io::Read::read(&mut f, &mut head) else {
        return false;
    };
    let h = &head[..n];
    h.starts_with(b"\x02#!SILK_V3") || h.starts_with(b"#!SILK_V3")
}

fn decode_silk_to_wav16k(src: &Path) -> Result<tempfile::NamedTempFile> {
    let raw = fs::read(src)?;
    let _stripped;
    let dec_in: &Path = if raw.starts_with(b"\x02#!SILK_V3") {
        let mut f = tempfile::NamedTempFile::new()?;
        std::io::Write::write_all(&mut f, &raw[1..])?;
        _stripped = Some(f);
        _stripped.as_ref().unwrap().path()
    } else {
        _stripped = None;
        src
    };
    let pcm_tmp = tempfile::NamedTempFile::new()?;
    let dec = Command::new("silk-v3-decoder")
        .arg(dec_in)
        .arg(pcm_tmp.path())
        .args(["-Fs_API", "24000"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .context("failed to invoke silk-v3-decoder")?;
    ensure!(dec.success(), "silk-v3-decoder exited with {dec}");

    let wav_tmp = tempfile::Builder::new().suffix(".wav").tempfile()?;
    let ff = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "s16le",
            "-ar",
            "24000",
            "-ac",
            "1",
            "-i",
        ])
        .arg(pcm_tmp.path())
        .args(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
        .arg(wav_tmp.path())
        .status()
        .context("failed to invoke ffmpeg")?;
    ensure!(ff.success(), "ffmpeg WAV conversion exited with {ff}");
    Ok(wav_tmp)
}

fn decode_opus_raw_v1_to_wav16k(src: &Path) -> Result<tempfile::NamedTempFile> {
    use std::io::Write as _;
    let raw = fs::read(src)?;
    let ogg_bytes = crate::media::remux_opus_raw_v1_to_ogg(&raw)?;
    let wav_tmp = tempfile::Builder::new().suffix(".wav").tempfile()?;
    // Pipe in-memory Ogg directly to ffmpeg stdin so no intermediate `.ogg` temp file hits disk.
    let mut child = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-f", "ogg", "-i", "pipe:0"])
        .args(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
        .arg(wav_tmp.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("failed to invoke ffmpeg for OPUS_RAW_V1")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&ogg_bytes)?;
    }
    let ff = child.wait().context("failed to wait for ffmpeg")?;
    ensure!(
        ff.success(),
        "ffmpeg OPUS_RAW_V1 -> WAV conversion exited with {ff}"
    );
    Ok(wav_tmp)
}

fn is_hevc_or_heic(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 16];
    let Ok(n) = std::io::Read::read(&mut f, &mut head) else {
        return false;
    };
    let h = &head[..n];
    h.starts_with(&[0x00, 0x00, 0x00, 0x01])
        || (h.len() >= 12
            && &h[4..8] == b"ftyp"
            && matches!(&h[8..12], b"heic" | b"heix" | b"mif1"))
}

fn decode_image_to_png(src: &Path) -> Result<tempfile::NamedTempFile> {
    let mut head = [0u8; 4];
    let is_raw_hevc = fs::File::open(src)
        .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
        .map(|n| {
            (n >= 4 && head == [0x00, 0x00, 0x00, 0x01])
                || (n >= 3 && head[..3] == [0x00, 0x00, 0x01])
        })
        .unwrap_or(false);
    let png_tmp = tempfile::Builder::new().suffix(".png").tempfile()?;
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error"]);
    if is_raw_hevc {
        cmd.args(["-f", "hevc"]);
    }
    let ff = cmd
        .arg("-i")
        .arg(src)
        .args(["-frames:v", "1", "-update", "1"])
        .arg(png_tmp.path())
        .status()
        .context("failed to invoke ffmpeg")?;
    ensure!(ff.success(), "ffmpeg PNG conversion exited with {ff}");
    Ok(png_tmp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{AttachmentInput, IngestRecord, MessageInput};

    #[tokio::test]
    async fn lock_free_enrich_does_not_hold_write_lock_during_inference() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().to_path_buf();
        let sha = {
            let mut db = ArchiveDb::init(&root, "personal")?;
            let (sha, len) = objects::put_bytes(db.paths(), b"fake-png-bytes-for-lock-test")?;
            db.ingest_batch(&[IngestRecord::Message(MessageInput {
                msg_key: "srv:room_l:1".into(),
                source_key: None,
                room_id: "room_l".into(),
                sender: "wxid_a".into(),
                server_id: Some(1),
                msg_type: 3,
                sub_type: 0,
                sent_ts: 1_700_000_000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: String::new(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![AttachmentInput {
                    slot: "main".into(),
                    role: "image".into(),
                    quality: "original".into(),
                    blob_sha256: Some(sha.clone()),
                    thumb_sha256: None,
                    bytes: Some(len),
                    mime: Some("image/png".into()),
                    filename: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                }],
            })])?;
            sha
        };

        // Create a tiny helper script that sleeps 500ms (simulating slow Whisper/OCR inference)
        // and prints JSON text.
        let script = root.join("slow_ocr.sh");
        fs::write(&script, "#!/bin/sh\nsleep 0.5\necho '{\"text\":\"锁外识别结果\"}'\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        }

        let opts = EnrichOptions {
            kind: "ocr".into(),
            cmd: Some(format!("{} {{file}}", script.display())),
            endpoint: None,
            model: "test-ocr".into(),
            since: None,
            room: None,
            limit: 10,
            force: false,
            min_bytes: 1,
            concurrency: 2,
            no_index: false,
        };

        let root_enrich = root.clone();
        let enrich_handle =
            tokio::spawn(async move { run_enrich_lock_free(&root_enrich, &opts).await });

        // Give enrich 120ms to finish its readonly candidate scan and enter inference.
        tokio::time::sleep(Duration::from_millis(120)).await;

        // Acquire write.lock and ingest a live message WHILE inference is still running!
        let start = std::time::Instant::now();
        {
            let mut writer = ArchiveDb::open(&root)?;
            writer.ingest_batch(&[IngestRecord::Message(MessageInput {
                msg_key: "srv:room_l:2".into(),
                source_key: None,
                room_id: "room_l".into(),
                sender: "wxid_a".into(),
                server_id: Some(2),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1_700_000_005,
                sort_seq: 2,
                outgoing: false,
                recalled: false,
                text: "推理期间实时入库不阻塞".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            })])?;
        }
        let ingest_elapsed = start.elapsed();
        assert!(
            ingest_elapsed < Duration::from_millis(300),
            "concurrent ingest must not wait for 500ms inference (took {ingest_elapsed:?})"
        );

        let rep = enrich_handle.await??;
        assert_eq!(rep.enriched, 1);

        let ro = ArchiveDb::open_readonly(&root)?;
        let ocr_text: Option<String> = ro.conn().query_row(
            "SELECT ocr_text FROM blobs WHERE sha256 = ?1",
            [&sha],
            |r| r.get(0),
        )?;
        assert_eq!(ocr_text.as_deref(), Some("锁外识别结果"));

        // Verify local_state.json stayed tiny (no enrich_attempts map stored in JSON).
        let local_raw = fs::read_to_string(ro.paths().local_state_path())?;
        assert!(
            !local_raw.contains("enrich_attempts"),
            "enrich_attempts must live in SQLite, not local_state.json"
        );
        Ok(())
    }
}
