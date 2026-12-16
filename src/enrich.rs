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
    /// Retry only previously failed (`err:...`) blobs recorded in `enrich_attempts`.
    pub retry_errors: bool,
    /// Retry previously `empty` blobs recorded with a different (or NULL) `model` than `opts.model`.
    pub retry_stale_empty: bool,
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
    ensure!(
        !(opts.force && (opts.retry_errors || opts.retry_stale_empty)),
        "--force cannot be combined with --retry-errors or --retry-stale-empty"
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

    let shas: Vec<String> = if opts.retry_errors || opts.retry_stale_empty {
        if !has_attempts_table {
            return Ok(Vec::new());
        }
        let attempt_filter = match (opts.retry_errors, opts.retry_stale_empty) {
            (true, true) => format!(
                "(ea.outcome LIKE 'err:%' OR (ea.outcome = 'empty' AND ea.model IS NOT :model AND {null_col} IS NULL))"
            ),
            (true, false) => "ea.outcome LIKE 'err:%'".to_string(),
            (false, true) => {
                format!("ea.outcome = 'empty' AND ea.model IS NOT :model AND {null_col} IS NULL")
            }
            (false, false) => unreachable!(),
        };
        if opts.since.is_none() && opts.room.is_none() {
            let sql = format!(
                "SELECT ea.blob_sha256
                 FROM enrich_attempts ea
                 CROSS JOIN blobs b ON b.sha256 = ea.blob_sha256
                 WHERE ea.kind = :kind
                   AND {attempt_filter}
                   AND b.status = 'present'
                   AND b.bytes >= :min_bytes
                   AND EXISTS (
                       SELECT 1 FROM message_attachments ma
                       WHERE ma.blob_sha256 = ea.blob_sha256
                         AND ma.blob_sha256 IS NOT NULL
                         AND ma.role = :role
                   )
                 ORDER BY ea.attempted_ms ASC, ea.blob_sha256 ASC
                 LIMIT :limit"
            );
            let mut stmt = db.conn().prepare(&sql)?;
            let mut rows = if opts.retry_stale_empty {
                stmt.query(rusqlite::named_params! {
                    ":kind": &opts.kind,
                    ":model": &opts.model,
                    ":min_bytes": opts.min_bytes as i64,
                    ":role": role_filter,
                    ":limit": opts.limit as i64,
                })?
            } else {
                stmt.query(rusqlite::named_params! {
                    ":kind": &opts.kind,
                    ":min_bytes": opts.min_bytes as i64,
                    ":role": role_filter,
                    ":limit": opts.limit as i64,
                })?
            };
            let mut out = Vec::with_capacity(opts.limit.min(1024));
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            out
        } else {
            let sql = format!(
                "SELECT ea.blob_sha256
                 FROM enrich_attempts ea
                 CROSS JOIN blobs b ON b.sha256 = ea.blob_sha256
                 JOIN message_attachments ma ON ma.blob_sha256 = ea.blob_sha256
                 JOIN messages m ON m.id = ma.message_id
                 WHERE ea.kind = :kind
                   AND {attempt_filter}
                   AND ma.blob_sha256 IS NOT NULL
                   AND b.status = 'present'
                   AND b.bytes >= :min_bytes
                   AND ma.role = :role
                   AND (:since = 0 OR m.sent_ts >= :since)
                   AND (:room = '' OR m.room_id = :room)
                 GROUP BY ea.blob_sha256
                 ORDER BY ea.attempted_ms ASC, ea.blob_sha256 ASC
                 LIMIT :limit"
            );
            let mut stmt = db.conn().prepare(&sql)?;
            let since_val = opts.since.unwrap_or(0);
            let room_val = opts.room.as_deref().unwrap_or("");
            let mut rows = if opts.retry_stale_empty {
                stmt.query(rusqlite::named_params! {
                    ":kind": &opts.kind,
                    ":model": &opts.model,
                    ":min_bytes": opts.min_bytes as i64,
                    ":role": role_filter,
                    ":since": since_val,
                    ":room": room_val,
                    ":limit": opts.limit as i64,
                })?
            } else {
                stmt.query(rusqlite::named_params! {
                    ":kind": &opts.kind,
                    ":min_bytes": opts.min_bytes as i64,
                    ":role": role_filter,
                    ":since": since_val,
                    ":room": room_val,
                    ":limit": opts.limit as i64,
                })?
            };
            let mut out = Vec::with_capacity(opts.limit.min(1024));
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            out
        }
    } else if opts.since.is_none() && opts.room.is_none() {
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
    use std::io::Write as _;
    let mut head = [0u8; 5];
    let head_len = fs::File::open(src)
        .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
        .unwrap_or(0);
    let is_raw_hevc = (head_len >= 4 && head[..4] == [0x00, 0x00, 0x00, 0x01])
        || (head_len >= 3 && head[..3] == [0x00, 0x00, 0x01]);
    let png_tmp = tempfile::Builder::new().suffix(".png").tempfile()?;
    if is_raw_hevc
        && !(head_len >= 5
            && head[..4] == [0x00, 0x00, 0x00, 0x01]
            && matches!(head[4], 0x40 | 0x42 | 0x44 | 0x46))
    {
        let raw = fs::read(src)?;
        if let Some(pos) = crate::media::raw_hevc_nal_offset(&raw).filter(|&p| p > 0) {
            let mut child = Command::new("ffmpeg")
                .args(["-y", "-loglevel", "error", "-f", "hevc", "-i", "pipe:0"])
                .args(["-frames:v", "1", "-update", "1"])
                .arg(png_tmp.path())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .context("failed to invoke ffmpeg")?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(&raw[pos..]);
            }
            let ff = child.wait().context("failed to wait for ffmpeg")?;
            ensure!(ff.success(), "ffmpeg PNG conversion exited with {ff}");
            return Ok(png_tmp);
        }
    }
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
            retry_errors: false,
            retry_stale_empty: false,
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

    #[tokio::test]
    async fn empty_coverage_model_tracking_and_retry_errors() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().to_path_buf();

        let (sha_ok, sha_empty_png, sha_empty_hevc, sha_err_to_text, sha_err_to_empty, sha_untouched, sha_voice_empty) = {
            let mut db = ArchiveDb::init(&root, "personal")?;
            let mut add_att = |idx: i64, room: &str, role: &str, mime: &str, payload: &[u8]| -> Result<String> {
                let (sha, len) = objects::put_bytes(db.paths(), payload)?;
                db.ingest_batch(&[IngestRecord::Message(MessageInput {
                    msg_key: format!("srv:{room}:{idx}"),
                    source_key: None,
                    room_id: room.into(),
                    sender: "wxid_a".into(),
                    server_id: Some(idx),
                    msg_type: if role == "voice" { 34 } else { 3 },
                    sub_type: 0,
                    sent_ts: 1_700_000_000 + idx,
                    sort_seq: idx,
                    outgoing: false,
                    recalled: false,
                    text: String::new(),
                    reply_to_key: None,
                    forwarded_json: None,
                    recall_target_server_id: None,
                    raw_json: "{}".into(),
                    attachments: vec![AttachmentInput {
                        slot: "main".into(),
                        role: role.into(),
                        quality: "original".into(),
                        blob_sha256: Some(sha.clone()),
                        thumb_sha256: None,
                        bytes: Some(len),
                        mime: Some(mime.into()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    }],
                })])?;
                Ok(sha)
            };

            let pad_10k = |prefix: &[u8]| -> Vec<u8> {
                let mut v = prefix.to_vec();
                v.resize(crate::db::DEFAULT_OCR_MIN_BYTES as usize, b'x');
                v
            };

            let sha_ok = add_att(1, "room_a", "image", "image/png", &pad_10k(b"CASE:OK:1\n"))?;
            let sha_empty_png = add_att(2, "room_a", "image", "image/png", &pad_10k(b"CASE:EMPTY:2\n"))?;
            // Simulate a WeChat WXGF image stored with `video/hevc` MIME (without Annex-B prefix so
            // our test script handles it directly without invoking ffmpeg).
            let sha_empty_hevc = add_att(3, "room_a", "image", "video/hevc", &pad_10k(b"CASE:EMPTY:3\n"))?;
            let sha_err_to_text = add_att(4, "room_a", "image", "image/png", &pad_10k(b"CASE:FLAKY_TEXT:4\n"))?;
            let sha_err_to_empty = add_att(5, "room_b", "image", "image/png", &pad_10k(b"CASE:FLAKY_EMPTY:5\n"))?;
            let sha_untouched = add_att(6, "room_a", "image", "image/png", &pad_10k(b"CASE:UNTOUCHED:6\n"))?;
            let sha_voice_empty = add_att(7, "room_a", "voice", "audio/wav", b"CASE:EMPTY:7\n")?;
            // Also seed two noise blobs that must NOT inflate `ocr_total`:
            // (a) a tiny <10 KiB untouched chat icon/thumbnail, and
            // (b) a >=10 KiB non-chat image blob (e.g. avatar/emoticon not in message_attachments).
            let _sha_tiny_icon = add_att(8, "room_a", "image", "image/png", b"CASE:TINY:8\n")?;
            let (sha_non_chat, non_chat_len) = objects::put_bytes(db.paths(), &pad_10k(b"AVATAR"))?;
            db.conn().execute(
                "INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
                 VALUES (?1, ?2, 'image/png', 'image', 'present', 1700000000000)",
                rusqlite::params![&sha_non_chat, non_chat_len as i64],
            )?;
            (
                sha_ok,
                sha_empty_png,
                sha_empty_hevc,
                sha_err_to_text,
                sha_err_to_empty,
                sha_untouched,
                sha_voice_empty,
            )
        };

        // Helper script whose behavior is controlled by a state file (`fail` vs `recover`).
        let mode_file = root.join("mode.txt");
        fs::write(&mode_file, "fail")?;
        let script = root.join("mock_engine.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 CONTENT=$(head -n 1 \"$1\")\n\
                 MODE=$(cat \"{}\")\n\
                 case \"$CONTENT\" in\n\
                   CASE:OK:*) echo '{{\"text\":\"正常文字\"}}' ;;\n\
                   CASE:EMPTY:*) echo '{{\"text\":\"\"}}' ;;\n\
                   CASE:UNTOUCHED:*) echo '{{\"text\":\"不应被retry-errors触发\"}}' ;;\n\
                   CASE:FLAKY_TEXT:*)\n\
                     if [ \"$MODE\" = \"fail\" ]; then echo 'boom' >&2; exit 1; else echo '{{\"text\":\"重试恢复文字\"}}'; fi ;;\n\
                   CASE:FLAKY_EMPTY:*)\n\
                     if [ \"$MODE\" = \"fail\" ]; then echo 'boom' >&2; exit 1; else echo '{{\"text\":\"\"}}'; fi ;;\n\
                   *) exit 1 ;;\n\
                 esac\n",
                mode_file.display()
            ),
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        }

        // Reject conflicting flags.
        let bad = EnrichOptions {
            kind: "ocr".into(),
            cmd: Some(format!("{} {{file}}", script.display())),
            endpoint: None,
            model: "ocr-v1".into(),
            since: None,
            room: None,
            limit: 10,
            force: true,
            retry_errors: true,
            retry_stale_empty: false,
            min_bytes: 1,
            concurrency: 1,
            no_index: true,
        };
        assert!(run_enrich_lock_free(&root, &bad).await.is_err());

        // Pass 1: run normal OCR across the initial 6 eligible (>=10 KiB) chat images.
        let rep1 = run_enrich_lock_free(
            &root,
            &EnrichOptions {
                kind: "ocr".into(),
                cmd: Some(format!("{} {{file}}", script.display())),
                endpoint: None,
                model: "ocr-v1".into(),
                since: None,
                room: None,
                limit: 10,
                force: false,
                retry_errors: false,
                retry_stale_empty: false,
                min_bytes: crate::db::DEFAULT_OCR_MIN_BYTES as u64,
                concurrency: 2,
                no_index: true,
            },
        )
        .await?;
        // sha_ok + sha_untouched enriched (2), sha_empty_png + sha_empty_hevc empty (2),
        // sha_err_to_text + sha_err_to_empty failed (2).
        assert_eq!(rep1.scanned, 6);
        assert_eq!(rep1.enriched, 2);
        assert_eq!(rep1.skipped_empty, 2);
        assert_eq!(rep1.failed, 2);

        // Also run voice enrichment so sha_voice_empty becomes `empty`.
        let rep_v = run_enrich_lock_free(
            &root,
            &EnrichOptions {
                kind: "transcript".into(),
                cmd: Some(format!("{} {{file}}", script.display())),
                endpoint: None,
                model: "whisper-v1".into(),
                since: None,
                room: None,
                limit: 10,
                force: false,
                retry_errors: false,
                retry_stale_empty: false,
                min_bytes: 1,
                concurrency: 1,
                no_index: true,
            },
        )
        .await?;
        assert_eq!(rep_v.skipped_empty, 1);

        // Verify `model` was persisted in `enrich_attempts` for both `empty` and `err:...` rows.
        {
            let ro = ArchiveDb::open_readonly(&root)?;
            let get_attempt = |kind: &str, sha: &str| -> Result<(String, Option<String>)> {
                ro.conn()
                    .query_row(
                        "SELECT outcome, model FROM enrich_attempts WHERE kind = ?1 AND blob_sha256 = ?2",
                        rusqlite::params![kind, sha],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(Into::into)
            };
            let (out_ep, mod_ep) = get_attempt("ocr", &sha_empty_png)?;
            assert_eq!(out_ep, "empty");
            assert_eq!(mod_ep.as_deref(), Some("ocr-v1"));

            let (out_eh, mod_eh) = get_attempt("ocr", &sha_empty_hevc)?;
            assert_eq!(out_eh, "empty");
            assert_eq!(mod_eh.as_deref(), Some("ocr-v1"));

            let (out_err, mod_err) = get_attempt("ocr", &sha_err_to_text)?;
            assert!(out_err.starts_with("err:"));
            assert_eq!(mod_err.as_deref(), Some("ocr-v1"));

            let (out_v, mod_v) = get_attempt("transcript", &sha_voice_empty)?;
            assert_eq!(out_v, "empty");
            assert_eq!(mod_v.as_deref(), Some("whisper-v1"));

            // Coverage must include `empty` (both image/png and video/hevc WXGF) and NOT count `err:...` as done!
            // Present image blobs: 5 image/png + 1 video/hevc (counted via empty ocr attempt) = 6 total;
            // done = 2 text + 2 empty = 4; errors = 2 not done.
            // Present voice blobs: 1 audio/wav, 1 empty -> done = 1, total = 1.
            let cov = ro.enrich_coverage()?;
            assert_eq!(cov, (4, 6, 1, 1));
            let st = ro.status_summary()?;
            assert_eq!((st.ocr_done, st.ocr_total, st.voice_done, st.voice_total), (4, 6, 1, 1));
        }

        // Ingest a brand-new untouched >=10 KiB chat image BEFORE running `--retry-errors`.
        let sha_new_untouched = {
            let mut db = ArchiveDb::open(&root)?;
            let mut untouched_buf = b"CASE:UNTOUCHED:99\n".to_vec();
            untouched_buf.resize(crate::db::DEFAULT_OCR_MIN_BYTES as usize, b'x');
            let (sha, len) = objects::put_bytes(db.paths(), &untouched_buf)?;
            db.ingest_batch(&[IngestRecord::Message(MessageInput {
                msg_key: "srv:room_a:99".into(),
                source_key: None,
                room_id: "room_a".into(),
                sender: "wxid_a".into(),
                server_id: Some(99),
                msg_type: 3,
                sub_type: 0,
                sent_ts: 1_700_000_099,
                sort_seq: 99,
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

        // Switch mock engine to recover mode and run `--retry-errors` scoped to `room_a` first.
        fs::write(&mode_file, "recover")?;
        let rep_retry_room = run_enrich_lock_free(
            &root,
            &EnrichOptions {
                kind: "ocr".into(),
                cmd: Some(format!("{} {{file}}", script.display())),
                endpoint: None,
                model: "ocr-v2".into(),
                since: None,
                room: Some("room_a".into()),
                limit: 10,
                force: false,
                retry_errors: true,
                retry_stale_empty: false,
                min_bytes: 1,
                concurrency: 2,
                no_index: true,
            },
        )
        .await?;
        // Only `sha_err_to_text` is in `room_a` with `err:...` (must NOT touch `sha_new_untouched`,
        // `sha_empty_png`, `sha_empty_hevc`, `sha_ok`, or `sha_untouched`).
        assert_eq!(rep_retry_room.scanned, 1);
        assert_eq!(rep_retry_room.enriched, 1);

        // Now run `--retry-errors` across all rooms -> only `sha_err_to_empty` remains!
        let rep_retry_all = run_enrich_lock_free(
            &root,
            &EnrichOptions {
                kind: "ocr".into(),
                cmd: Some(format!("{} {{file}}", script.display())),
                endpoint: None,
                model: "ocr-v2".into(),
                since: None,
                room: None,
                limit: 10,
                force: false,
                retry_errors: true,
                retry_stale_empty: false,
                min_bytes: 1,
                concurrency: 2,
                no_index: true,
            },
        )
        .await?;
        assert_eq!(rep_retry_all.scanned, 1);
        assert_eq!(rep_retry_all.skipped_empty, 1);

        // Running `--retry-errors` again now finds 0 candidates.
        let rep_retry_none = run_enrich_lock_free(
            &root,
            &EnrichOptions {
                kind: "ocr".into(),
                cmd: Some(format!("{} {{file}}", script.display())),
                endpoint: None,
                model: "ocr-v2".into(),
                since: None,
                room: None,
                limit: 10,
                force: false,
                retry_errors: true,
                retry_stale_empty: false,
                min_bytes: 1,
                concurrency: 2,
                no_index: true,
            },
        )
        .await?;
        assert_eq!(rep_retry_none.scanned, 0);

        // Verify final DB state and coverage.
        let ro = ArchiveDb::open_readonly(&root)?;
        let recovered_text: Option<String> = ro.conn().query_row(
            "SELECT ocr_text FROM blobs WHERE sha256 = ?1",
            [&sha_err_to_text],
            |r| r.get(0),
        )?;
        assert_eq!(recovered_text.as_deref(), Some("重试恢复文字"));
        let err_row_gone: bool = ro.conn().query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM enrich_attempts WHERE kind = 'ocr' AND blob_sha256 = ?1)",
            [&sha_err_to_text],
            |r| r.get(0),
        )?;
        assert!(err_row_gone);

        // `sha_err_to_empty` transitioned from `err:...` (ocr-v1) to `empty` (ocr-v2).
        let (out_fe, mod_fe): (String, Option<String>) = ro.conn().query_row(
            "SELECT outcome, model FROM enrich_attempts WHERE kind = 'ocr' AND blob_sha256 = ?1",
            [&sha_err_to_empty],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(out_fe, "empty");
        assert_eq!(mod_fe.as_deref(), Some("ocr-v2"));

        // `sha_new_untouched` is still untouched (NULL ocr_text, no enrich_attempts row).
        let untouched_text: Option<String> = ro.conn().query_row(
            "SELECT ocr_text FROM blobs WHERE sha256 = ?1",
            [&sha_new_untouched],
            |r| r.get(0),
        )?;
        assert!(untouched_text.is_none());

        // Coverage now: 7 total images (6 image/png + 1 video/hevc), 6 done (3 text + 3 empty), 1 untouched.
        assert_eq!(ro.enrich_coverage()?, (6, 7, 1, 1));
        let _ = (sha_ok, sha_untouched);
        Ok(())
    }

    #[test]
    fn migrate_adds_model_column_to_legacy_enrich_attempts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().to_path_buf();
        {
            let db = ArchiveDb::init(&root, "personal")?;
            // Recreate `enrich_attempts` without the `model` column to simulate an existing archive.
            db.conn().execute_batch(
                "DROP TABLE enrich_attempts;
                 CREATE TABLE enrich_attempts (
                     kind         TEXT NOT NULL,
                     blob_sha256  TEXT NOT NULL,
                     outcome      TEXT NOT NULL,
                     attempted_ms INTEGER NOT NULL,
                     PRIMARY KEY (kind, blob_sha256)
                 ) STRICT, WITHOUT ROWID;
                 INSERT INTO enrich_attempts (kind, blob_sha256, outcome, attempted_ms)
                 VALUES ('ocr', 'deadbeef', 'empty', 1700000000000);",
            )?;
        }

        // Re-opening read-write triggers migration and preserves existing rows with `model = NULL`.
        let db = ArchiveDb::open(&root)?;
        let (outcome, model): (String, Option<String>) = db.conn().query_row(
            "SELECT outcome, model FROM enrich_attempts WHERE kind = 'ocr' AND blob_sha256 = 'deadbeef'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(outcome, "empty");
        assert!(model.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn retry_stale_empty_reprocesses_only_older_or_null_model_empty_attempts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().to_path_buf();

        let (sha_null_model_recovers, sha_old_model_stays_empty, sha_same_model_empty, sha_err, sha_untouched) = {
            let mut db = ArchiveDb::init(&root, "personal")?;
            let mut add_img = |idx: i64, payload: &[u8]| -> Result<String> {
                let (sha, len) = objects::put_bytes(db.paths(), payload)?;
                db.ingest_batch(&[IngestRecord::Message(MessageInput {
                    msg_key: format!("srv:room_m:{idx}"),
                    source_key: None,
                    room_id: "room_m".into(),
                    sender: "wxid_a".into(),
                    server_id: Some(idx),
                    msg_type: 3,
                    sub_type: 0,
                    sent_ts: 1_700_000_000 + idx,
                    sort_seq: idx,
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
                Ok(sha)
            };

            let s1 = add_img(1, b"STALE:RECOVER")?;
            let s2 = add_img(2, b"STALE:STILL_EMPTY")?;
            let s3 = add_img(3, b"SAME:SHOULD_NOT_RUN")?;
            let s4 = add_img(4, b"ERR:RECOVER")?;
            let s5 = add_img(5, b"UNTOUCHED:SHOULD_NOT_RUN")?;

            // Seed enrich_attempts directly with NULL model, older model, current model, and err.
            db.conn().execute(
                "INSERT INTO enrich_attempts (kind, blob_sha256, outcome, model, attempted_ms)
                 VALUES ('ocr', ?1, 'empty', NULL, 100),
                        ('ocr', ?2, 'empty', 'pp-ocrv5', 200),
                        ('ocr', ?3, 'empty', 'pp-ocrv6', 300),
                        ('ocr', ?4, 'err:timeout', 'pp-ocrv5', 400)",
                rusqlite::params![&s1, &s2, &s3, &s4],
            )?;
            (s1, s2, s3, s4, s5)
        };

        let script = root.join("model_v6.sh");
        fs::write(
            &script,
            "#!/bin/sh\n\
             CONTENT=$(cat \"$1\")\n\
             case \"$CONTENT\" in\n\
               STALE:RECOVER) echo '{\"text\":\"新模型识别出的文字\"}' ;;\n\
               STALE:STILL_EMPTY) echo '{\"text\":\"\"}' ;;\n\
               ERR:RECOVER) echo '{\"text\":\"报错恢复文字\"}' ;;\n\
               *) echo 'unexpected invocation' >&2; exit 2 ;;\n\
             esac\n",
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        }

        // Reject `--force` + `--retry-stale-empty`.
        assert!(run_enrich_lock_free(
            &root,
            &EnrichOptions {
                kind: "ocr".into(),
                cmd: Some(format!("{} {{file}}", script.display())),
                endpoint: None,
                model: "pp-ocrv6".into(),
                since: None,
                room: None,
                limit: 10,
                force: true,
                retry_errors: false,
                retry_stale_empty: true,
                min_bytes: 1,
                concurrency: 1,
                no_index: true,
            }
        )
        .await
        .is_err());

        // Pass 1: `--retry-stale-empty --model pp-ocrv6` must select ONLY s1 (NULL model) and s2 (pp-ocrv5).
        // s3 (already pp-ocrv6), s4 (err), and s5 (untouched) must NOT be touched.
        let rep1 = run_enrich_lock_free(
            &root,
            &EnrichOptions {
                kind: "ocr".into(),
                cmd: Some(format!("{} {{file}}", script.display())),
                endpoint: None,
                model: "pp-ocrv6".into(),
                since: None,
                room: None,
                limit: 10,
                force: false,
                retry_errors: false,
                retry_stale_empty: true,
                min_bytes: 1,
                concurrency: 2,
                no_index: true,
            },
        )
        .await?;
        assert_eq!(rep1.scanned, 2);
        assert_eq!(rep1.enriched, 1);
        assert_eq!(rep1.skipped_empty, 1);
        assert_eq!(rep1.failed, 0);

        // Pass 2: running `--retry-stale-empty --model pp-ocrv6` again scans 0 because s1 is now
        // enriched and s2's `empty` row was stamped with `model = 'pp-ocrv6'`.
        let rep2 = run_enrich_lock_free(
            &root,
            &EnrichOptions {
                kind: "ocr".into(),
                cmd: Some(format!("{} {{file}}", script.display())),
                endpoint: None,
                model: "pp-ocrv6".into(),
                since: None,
                room: None,
                limit: 10,
                force: false,
                retry_errors: false,
                retry_stale_empty: true,
                min_bytes: 1,
                concurrency: 2,
                no_index: true,
            },
        )
        .await?;
        assert_eq!(rep2.scanned, 0);

        // Pass 3: combining `--retry-errors --retry-stale-empty --model pp-ocrv7` picks up
        // BOTH `s4` (err) AND `s2` (empty under pp-ocrv6 != pp-ocrv7) — wait, s3 would also match
        // pp-ocrv7 so test combined with `--model pp-ocrv6` first to confirm only `s4` runs!
        let rep3 = run_enrich_lock_free(
            &root,
            &EnrichOptions {
                kind: "ocr".into(),
                cmd: Some(format!("{} {{file}}", script.display())),
                endpoint: None,
                model: "pp-ocrv6".into(),
                since: None,
                room: None,
                limit: 10,
                force: false,
                retry_errors: true,
                retry_stale_empty: true,
                min_bytes: 1,
                concurrency: 2,
                no_index: true,
            },
        )
        .await?;
        assert_eq!(rep3.scanned, 1);
        assert_eq!(rep3.enriched, 1);

        let ro = ArchiveDb::open_readonly(&root)?;
        let t1: Option<String> = ro.conn().query_row(
            "SELECT ocr_text FROM blobs WHERE sha256 = ?1",
            [&sha_null_model_recovers],
            |r| r.get(0),
        )?;
        assert_eq!(t1.as_deref(), Some("新模型识别出的文字"));

        let (o2, m2): (String, Option<String>) = ro.conn().query_row(
            "SELECT outcome, model FROM enrich_attempts WHERE kind = 'ocr' AND blob_sha256 = ?1",
            [&sha_old_model_stays_empty],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(o2, "empty");
        assert_eq!(m2.as_deref(), Some("pp-ocrv6"));

        let t4: Option<String> = ro.conn().query_row(
            "SELECT ocr_text FROM blobs WHERE sha256 = ?1",
            [&sha_err],
            |r| r.get(0),
        )?;
        assert_eq!(t4.as_deref(), Some("报错恢复文字"));

        let t5: Option<String> = ro.conn().query_row(
            "SELECT ocr_text FROM blobs WHERE sha256 = ?1",
            [&sha_untouched],
            |r| r.get(0),
        )?;
        assert!(t5.is_none());
        let _ = sha_same_model_empty;
        Ok(())
    }
}
