//! Decoupled, resumable optional OCR and Whisper speech transcription runner (`wx-db enrich`).
//!
//! Invokes a user-configured local CLI command (`--cmd`) or local HTTP endpoint (`--endpoint`).
//! No AI model or GPU runtime is compiled into `wx-db`.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::task::JoinSet;

use crate::{db::ArchiveDb, search};

mod select;
#[cfg(test)]
mod tests;

use select::{commit_enrich_batch, select_candidates};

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

const COMMIT_BATCH_SIZE: usize = 64;
const SEARCH_SYNC_BATCH_THRESHOLD: usize = 256;
const MAX_ENRICH_MEDIA_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ENRICH_AUDIO_INPUT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FFMPEG_IMAGE_PIXELS: &str = "64000000";

/// Typed error returned when the configured enrichment HTTP sidecar cannot be reached
/// (transport connect/timeout/request failure or HTTP 502/503/504 after all retries).
#[derive(Debug, Clone)]
pub struct EnrichUnreachableError(pub String);

impl std::fmt::Display for EnrichUnreachableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EnrichUnreachableError {}

#[derive(Debug)]
struct HttpStatusError(reqwest::StatusCode);

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "enrich endpoint returned HTTP {}", self.0)
    }
}

impl std::error::Error for HttpStatusError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpFailureKind {
    Connect,
    Transient,
    Other,
}

fn classify_http_error(err: &anyhow::Error) -> HttpFailureKind {
    for cause in err.chain() {
        if let Some(req_err) = cause.downcast_ref::<reqwest::Error>() {
            if req_err.is_connect() {
                return HttpFailureKind::Connect;
            }
            if req_err.is_timeout() || req_err.is_request() {
                return HttpFailureKind::Transient;
            }
        }
        if let Some(status_err) = cause.downcast_ref::<HttpStatusError>() {
            if matches!(status_err.0.as_u16(), 502 | 503 | 504) {
                return HttpFailureKind::Transient;
            }
        }
    }
    HttpFailureKind::Other
}

enum WorkerResult {
    MissingFile,
    DecodeErr(String),
    EngineOk(String, Option<String>),
    EngineErr(String),
}

type CompletedWork = (String, WorkerResult);

enum CandidateOutcome {
    Completed(CompletedWork),
    EndpointUnreachable {
        sha: String,
        err: String,
        connect_refused: bool,
    },
}

/// Run enrichment without holding `write.lock` during candidate scan or AI inference.
///
/// 1. Scans candidates via `ArchiveDb::open_readonly` (zero write lock).
/// 2. Decodes SILK/HEVC and invokes Whisper/OCR HTTP or CLI concurrently (zero write lock).
/// 3. Briefly acquires `ArchiveDb::open` only to commit completed batches (merging fresh
///    `local_state` so concurrent OCR & voice workers never clobber each other), then releases
///    `write.lock` immediately so live `ingest` / `ingest-stream` is never blocked by inference.
///    Tantivy `sync_dirty` is decoupled from SQLite commit batches and runs only every
///    `SEARCH_SYNC_BATCH_THRESHOLD` enriched blobs and once at the end of the run.
///
/// Accepts an async commit callback so `wx-server` routes all SQLite + Tantivy commit batches
/// through its persistent `WriteActor` without acquiring a second `write.lock`.
pub async fn run_enrich_with_commit<F, Fut, P>(
    root: &Path,
    opts: &EnrichOptions,
    mut commit: F,
    mut on_progress: P,
) -> Result<EnrichReport>
where
    F: FnMut(Box<dyn FnOnce(&mut ArchiveDb) -> Result<(EnrichReport, usize)> + Send + 'static>) -> Fut,
    Fut: std::future::Future<Output = Result<(EnrichReport, usize)>>,
    P: FnMut(u64, u64),
{
    validate_options(opts)?;
    let root_ro = root.to_path_buf();
    let opts_ro = opts.clone();
    let candidates = tokio::task::spawn_blocking(move || -> Result<_> {
        let ro = ArchiveDb::open_readonly(&root_ro)?;
        select_candidates(&ro, &opts_ro)
    })
    .await
    .context("enrich candidate snapshot task panicked")??;

    let total = candidates.len() as u64;
    on_progress(0, total);
    let mut report = EnrichReport {
        scanned: candidates.len(),
        ..Default::default()
    };
    if candidates.is_empty() {
        return Ok(report);
    }

    let mut runner = EnrichRunner::new(candidates, opts)?;
    let mut pending_commit: Vec<CompletedWork> = Vec::with_capacity(COMMIT_BATCH_SIZE);
    let mut enriched_since_search_sync = 0usize;
    let mut processed = 0u64;
    let mut any_engine_ok = false;
    let mut abort_unreachable_err: Option<String> = None;
    let mut last_unreachable_err: Option<String> = None;
    let mut non_unreachable_errors = 0usize;

    while let Some(joined) = runner.next().await {
        match joined {
            Ok(CandidateOutcome::Completed(item)) => {
                if matches!(item.1, WorkerResult::EngineOk(_, _)) {
                    any_engine_ok = true;
                } else {
                    non_unreachable_errors += 1;
                }
                processed += 1;
                on_progress(processed, total);
                pending_commit.push(item);
                if pending_commit.len() >= COMMIT_BATCH_SIZE {
                    let batch = std::mem::take(&mut pending_commit);
                    let opts_rw = opts.clone();
                    let mut rep_in = report;
                    let mut pending_sync = enriched_since_search_sync;
                    let (rep_out, sync_out) = commit(Box::new(move |db| {
                        let newly_enriched =
                            commit_enrich_batch(db, &opts_rw, batch, &mut rep_in, false)?;
                        pending_sync += newly_enriched;
                        if !opts_rw.no_index && pending_sync >= SEARCH_SYNC_BATCH_THRESHOLD {
                            let _ = search::sync_dirty(db)?;
                            pending_sync = 0;
                        }
                        Ok((rep_in, pending_sync))
                    }))
                    .await?;
                    report = rep_out;
                    enriched_since_search_sync = sync_out;
                }
            }
            Ok(CandidateOutcome::EndpointUnreachable {
                sha,
                err,
                connect_refused,
            }) => {
                if connect_refused && !any_engine_ok {
                    // Sidecar refused connection before any blob succeeded: abort quickly
                    // without writing backoff rows that would mask a down service.
                    runner.abort_remaining();
                    abort_unreachable_err = Some(err);
                    break;
                }
                // Per-blob timeout/5xx or mid-batch blip: record backoff on this blob so a single
                // poison input cannot starve the rest of the queue indefinitely.
                if connect_refused {
                    runner.fill();
                }
                last_unreachable_err = Some(err.clone());
                processed += 1;
                on_progress(processed, total);
                pending_commit.push((sha, WorkerResult::EngineErr(format!("err:{err}"))));
            }
            Err(_) => {
                non_unreachable_errors += 1;
                processed += 1;
                on_progress(processed, total);
                report.failed += 1;
            }
        }
    }

    if !pending_commit.is_empty() || (!opts.no_index && enriched_since_search_sync > 0) {
        let opts_rw = opts.clone();
        let mut rep_in = report;
        let mut pending_sync = enriched_since_search_sync;
        let (rep_out, _) = commit(Box::new(move |db| {
            if !pending_commit.is_empty() {
                pending_sync +=
                    commit_enrich_batch(db, &opts_rw, pending_commit, &mut rep_in, false)?;
            }
            if !opts_rw.no_index && pending_sync > 0 {
                let _ = search::sync_dirty(db)?;
            }
            Ok((rep_in, 0))
        }))
        .await?;
        report = rep_out;
    }

    if let Some(msg) = abort_unreachable_err {
        return Err(anyhow::Error::new(EnrichUnreachableError(msg)));
    }
    if !any_engine_ok && non_unreachable_errors == 0 && report.failed > 0 {
        if let Some(msg) = last_unreachable_err {
            return Err(anyhow::Error::new(EnrichUnreachableError(msg)));
        }
    }

    Ok(report)
}

pub async fn run_enrich_lock_free(root: &Path, opts: &EnrichOptions) -> Result<EnrichReport> {
    let root_buf = root.to_path_buf();
    run_enrich_with_commit(
        root,
        opts,
        move |apply| {
            let root_rw = root_buf.clone();
            async move {
                tokio::task::spawn_blocking(move || -> Result<(EnrichReport, usize)> {
                    let mut db = ArchiveDb::open(&root_rw)?;
                    apply(&mut db)
                })
                .await
                .context("enrich commit task panicked")?
            }
        },
        |_, _| {},
    )
    .await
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

    let mut runner = EnrichRunner::new(candidates, opts)?;
    let mut completed: Vec<CompletedWork> = Vec::with_capacity(report.scanned);
    let mut any_engine_ok = false;
    let mut abort_unreachable_err: Option<String> = None;
    let mut last_unreachable_err: Option<String> = None;
    let mut non_unreachable_errors = 0usize;
    while let Some(joined) = runner.next().await {
        match joined {
            Ok(CandidateOutcome::Completed(item)) => {
                if matches!(item.1, WorkerResult::EngineOk(_, _)) {
                    any_engine_ok = true;
                } else {
                    non_unreachable_errors += 1;
                }
                completed.push(item);
            }
            Ok(CandidateOutcome::EndpointUnreachable {
                sha,
                err,
                connect_refused,
            }) => {
                if connect_refused && !any_engine_ok {
                    runner.abort_remaining();
                    abort_unreachable_err = Some(err);
                    break;
                }
                if connect_refused {
                    runner.fill();
                }
                last_unreachable_err = Some(err.clone());
                completed.push((sha, WorkerResult::EngineErr(format!("err:{err}"))));
            }
            Err(_) => {
                non_unreachable_errors += 1;
                report.failed += 1;
            }
        }
    }
    if !completed.is_empty() {
        commit_enrich_batch(db, opts, completed, &mut report, true)?;
    }
    if let Some(msg) = abort_unreachable_err {
        return Err(anyhow::Error::new(EnrichUnreachableError(msg)));
    }
    if !any_engine_ok && non_unreachable_errors == 0 && report.failed > 0 {
        if let Some(msg) = last_unreachable_err {
            return Err(anyhow::Error::new(EnrichUnreachableError(msg)));
        }
    }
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

/// Resolve an enrichment HTTP endpoint for the requested `kind` (`"ocr"` or `"transcript"`).
///
/// If the caller supplies a bare sidecar base URL with no path (e.g., `http://wx-db-enrich:8788`
/// or `http://wx-db-enrich:8788/`), automatically append `/ocr` or `/transcribe`. Explicit paths
/// (e.g., `http://host:8788/ocr` or `http://host:8788/custom`) are preserved verbatim.
pub fn resolve_enrich_endpoint(endpoint: &str, kind: &str) -> String {
    let trimmed = endpoint.trim();
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed) {
        if parsed.path().is_empty() || parsed.path() == "/" {
            let suffix = if kind == "transcript" {
                "/transcribe"
            } else {
                "/ocr"
            };
            parsed.set_path(suffix);
            return parsed.to_string();
        }
    }
    trimmed.to_string()
}

struct WorkerConfig {
    kind: String,
    cmd: Option<String>,
    endpoint: Option<String>,
}

/// Bounded worker feeder keeping at most `concurrency` tasks spawned on `JoinSet` at any time.
struct EnrichRunner {
    pending: std::vec::IntoIter<(String, PathBuf)>,
    join_set: JoinSet<CandidateOutcome>,
    concurrency: usize,
    client: reqwest::Client,
    cfg: Arc<WorkerConfig>,
}

impl EnrichRunner {
    fn new(candidates: Vec<(String, PathBuf)>, opts: &EnrichOptions) -> Result<Self> {
        let concurrency = opts.concurrency.clamp(1, 32);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .pool_max_idle_per_host(concurrency.max(8))
            .build()?;
        let resolved_endpoint = opts
            .endpoint
            .as_deref()
            .map(|ep| resolve_enrich_endpoint(ep, &opts.kind));
        let mut runner = Self {
            pending: candidates.into_iter(),
            join_set: JoinSet::new(),
            concurrency,
            client,
            cfg: Arc::new(WorkerConfig {
                kind: opts.kind.clone(),
                cmd: opts.cmd.clone(),
                endpoint: resolved_endpoint,
            }),
        };
        runner.fill();
        Ok(runner)
    }

    fn fill(&mut self) {
        while self.join_set.len() < self.concurrency {
            let Some((sha, path)) = self.pending.next() else {
                break;
            };
            let client = self.client.clone();
            let cfg = Arc::clone(&self.cfg);
            self.join_set
                .spawn(async move { process_one_candidate(sha, path, client, cfg).await });
        }
    }

    fn abort_remaining(&mut self) {
        self.pending = Vec::new().into_iter();
        self.join_set.abort_all();
    }

    async fn next(
        &mut self,
    ) -> Option<std::result::Result<CandidateOutcome, tokio::task::JoinError>> {
        let res = self.join_set.join_next().await?;
        if !matches!(
            res,
            Ok(CandidateOutcome::EndpointUnreachable {
                connect_refused: true,
                ..
            })
        ) {
            self.fill();
        }
        Some(res)
    }
}

#[derive(Clone, Copy)]
enum DetectedFormat {
    Plain,
    Silk,
    OpusRawV1,
    RawHevc,
    Heic,
}

fn detect_format(head: &[u8], kind: &str) -> DetectedFormat {
    if kind == "transcript" {
        if crate::media::is_silk_bytes(head) {
            return DetectedFormat::Silk;
        }
        if crate::media::is_opus_raw_v1_bytes(head) {
            return DetectedFormat::OpusRawV1;
        }
    } else if kind == "ocr" {
        if crate::media::is_raw_hevc_bytes(head) {
            return DetectedFormat::RawHevc;
        }
        if crate::media::is_heic_bytes(head) {
            return DetectedFormat::Heic;
        }
    }
    DetectedFormat::Plain
}

fn cached_webp_derivative_path(blob_path: &Path) -> Option<PathBuf> {
    let root = blob_path.parent()?.parent()?.parent()?;
    let name = blob_path.file_name()?.to_str()?;
    if name.len() < 2 {
        return None;
    }
    Some(
        root.join("views/derivatives")
            .join(&name[..2])
            .join(format!("{name}.webp")),
    )
}

async fn process_one_candidate(
    sha: String,
    path: PathBuf,
    client: reqwest::Client,
    cfg: Arc<WorkerConfig>,
) -> CandidateOutcome {
    let mut f = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return CandidateOutcome::Completed((sha, WorkerResult::MissingFile)),
    };
    let meta = match f.metadata().await {
        Ok(m) if m.is_file() => m,
        _ => return CandidateOutcome::Completed((sha, WorkerResult::MissingFile)),
    };
    if meta.len() > MAX_ENRICH_MEDIA_BYTES {
        return CandidateOutcome::Completed((
            sha,
            WorkerResult::DecodeErr(format!(
                "err:blob-too-large:{} > {MAX_ENRICH_MEDIA_BYTES}",
                meta.len()
            )),
        ));
    }
    let mut head = [0u8; 16];
    let mut n = 0usize;
    while n < head.len() {
        match f.read(&mut head[n..]).await {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(err) => {
                return CandidateOutcome::Completed((
                    sha,
                    WorkerResult::DecodeErr(format!("err:read-head:{err}")),
                ));
            }
        }
    }
    let fmt = detect_format(&head[..n], &cfg.kind);

    if let Some(tpl) = cfg.cmd.clone() {
        drop(f);
        let decode_path = path;
        let prepared = tokio::task::spawn_blocking(
            move || -> std::result::Result<(PathBuf, Option<tempfile::NamedTempFile>), String> {
                match fmt {
                    DetectedFormat::Silk => decode_silk_to_wav16k_bytes(&decode_path)
                        .and_then(|b| write_bytes_to_scratch_file(".wav", &b))
                        .map(|tmp| (tmp.path().to_path_buf(), Some(tmp)))
                        .map_err(|err| format!("err:silk-decode:{err}")),
                    DetectedFormat::OpusRawV1 => decode_opus_raw_v1_to_wav16k_bytes(&decode_path)
                        .and_then(|b| write_bytes_to_scratch_file(".wav", &b))
                        .map(|tmp| (tmp.path().to_path_buf(), Some(tmp)))
                        .map_err(|err| format!("err:opus-raw-decode:{err}")),
                    DetectedFormat::RawHevc | DetectedFormat::Heic => {
                        if let Some(cand) =
                            cached_webp_derivative_path(&decode_path).filter(|p| p.is_file())
                        {
                            Ok((cand, None))
                        } else {
                            let is_raw_hevc = matches!(fmt, DetectedFormat::RawHevc);
                            decode_image_to_png_bytes(&decode_path, is_raw_hevc)
                                .and_then(|b| write_bytes_to_scratch_file(".png", &b))
                                .map(|tmp| (tmp.path().to_path_buf(), Some(tmp)))
                                .map_err(|err| format!("err:img-decode:{err}"))
                        }
                    }
                    DetectedFormat::Plain => Ok((decode_path, None)),
                }
            },
        )
        .await;

        let (effective_path, _tmp_guard) = match prepared {
            Ok(Ok(pair)) => pair,
            Ok(Err(msg)) => return CandidateOutcome::Completed((sha, WorkerResult::DecodeErr(msg))),
            Err(err) => {
                return CandidateOutcome::Completed((
                    sha,
                    WorkerResult::DecodeErr(format!("err:decode-join:{err}")),
                ));
            }
        };

        let res = match tokio::task::spawn_blocking(move || invoke_cli(&tpl, &effective_path)).await
        {
            Ok(r) => r,
            Err(e) => Err(anyhow::anyhow!("cli task panicked: {e}")),
        };
        let outcome = match res {
            Ok((text, segments_json)) => WorkerResult::EngineOk(text, segments_json),
            Err(err) => WorkerResult::EngineErr(format_error_chain(&err)),
        };
        return CandidateOutcome::Completed((sha, outcome));
    }

    let Some(ep) = cfg.endpoint.clone() else {
        return CandidateOutcome::Completed((
            sha,
            WorkerResult::EngineErr("err:no engine configured".into()),
        ));
    };

    // HTTP `--endpoint` path: normalize directly into in-memory `Vec<u8>` without temp WAV/PNG
    // writes or blocking `std::fs::read` calls on Tokio worker threads.
    let payload: std::result::Result<Vec<u8>, String> = match fmt {
        DetectedFormat::Plain => {
            let cap = (meta.len() as usize).min(MAX_ENRICH_MEDIA_BYTES as usize);
            let mut bytes = Vec::with_capacity(cap.max(n));
            bytes.extend_from_slice(&head[..n]);
            let remaining = MAX_ENRICH_MEDIA_BYTES.saturating_sub(n as u64);
            match f
                .take(remaining.saturating_add(1))
                .read_to_end(&mut bytes)
                .await
            {
                Ok(_) if bytes.len() as u64 <= MAX_ENRICH_MEDIA_BYTES => Ok(bytes),
                Ok(_) => Err(format!(
                    "err:blob-too-large:{} > {MAX_ENRICH_MEDIA_BYTES}",
                    bytes.len()
                )),
                Err(err) => Err(format!("err:read:{err}")),
            }
        }
        DetectedFormat::RawHevc | DetectedFormat::Heic => {
            drop(f);
            let cached = match cached_webp_derivative_path(&path) {
                Some(cand) => read_file_bounded_async(&cand, MAX_ENRICH_MEDIA_BYTES).await,
                None => None,
            };
            if let Some(webp_bytes) = cached {
                Ok(webp_bytes)
            } else {
                let is_raw_hevc = matches!(fmt, DetectedFormat::RawHevc);
                match tokio::task::spawn_blocking(move || {
                    decode_image_to_png_bytes(&path, is_raw_hevc)
                })
                .await
                {
                    Ok(Ok(bytes)) => Ok(bytes),
                    Ok(Err(err)) => Err(format!("err:img-decode:{err}")),
                    Err(err) => Err(format!("err:decode-join:{err}")),
                }
            }
        }
        DetectedFormat::OpusRawV1 => {
            drop(f);
            match tokio::task::spawn_blocking(move || decode_opus_raw_v1_to_wav16k_bytes(&path))
                .await
            {
                Ok(Ok(bytes)) => Ok(bytes),
                Ok(Err(err)) => Err(format!("err:opus-raw-decode:{err}")),
                Err(err) => Err(format!("err:decode-join:{err}")),
            }
        }
        DetectedFormat::Silk => {
            drop(f);
            match tokio::task::spawn_blocking(move || decode_silk_to_wav16k_bytes(&path)).await {
                Ok(Ok(bytes)) => Ok(bytes),
                Ok(Err(err)) => Err(format!("err:silk-decode:{err}")),
                Err(err) => Err(format!("err:decode-join:{err}")),
            }
        }
    };

    let bytes = match payload {
        Ok(b) => b,
        Err(msg) => return CandidateOutcome::Completed((sha, WorkerResult::DecodeErr(msg))),
    };

    match invoke_http_bytes(&client, &ep, bytes).await {
        Ok((text, segments_json)) => {
            CandidateOutcome::Completed((sha, WorkerResult::EngineOk(text, segments_json)))
        }
        Err(err) => match classify_http_error(&err) {
            HttpFailureKind::Connect | HttpFailureKind::Transient => {
                let connect_refused = classify_http_error(&err) == HttpFailureKind::Connect;
                let formatted = format_error_chain(&err);
                let msg = formatted
                    .strip_prefix("err:")
                    .unwrap_or(&formatted)
                    .to_string();
                CandidateOutcome::EndpointUnreachable {
                    sha,
                    err: msg,
                    connect_refused,
                }
            }
            HttpFailureKind::Other => {
                CandidateOutcome::Completed((sha, WorkerResult::EngineErr(format_error_chain(&err))))
            }
        },
    }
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
    let out = crate::media::run_command_output_timeout(
        &mut cmd,
        None,
        crate::media::ENRICH_CMD_TIMEOUT,
    )
    .with_context(|| format!("failed to execute {}", parts[0]))?;
    ensure!(
        out.status.success(),
        "enrich command exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    parse_engine_payload(&out.stdout)
}

const HTTP_MAX_ATTEMPTS: usize = 3;
const HTTP_RETRY_BACKOFF_MS: [u64; 2] = [250, 1_000];
const MAX_ERR_OUTCOME_BYTES: usize = 400;

/// Format an `anyhow::Error` with its full cause chain (`{err:#}`), collapsed to a single line
/// and safely truncated on a UTF-8 boundary so `enrich_attempts.outcome` preserves root causes
/// (e.g. connection refused, reset, timeout) without unbounded growth.
fn format_error_chain(err: &anyhow::Error) -> String {
    let raw = format!("err:{err:#}");
    let single_line: String = raw
        .chars()
        .map(|c| if matches!(c, '\r' | '\n') { ' ' } else { c })
        .collect();
    if single_line.len() <= MAX_ERR_OUTCOME_BYTES {
        return single_line;
    }
    let mut end = MAX_ERR_OUTCOME_BYTES;
    while end > 0 && !single_line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &single_line[..end])
}

async fn invoke_http_bytes(
    client: &reqwest::Client,
    endpoint: &str,
    bytes: Vec<u8>,
) -> Result<(String, Option<String>)> {
    // Ref-counted payload enables zero-copy retries across transient transport errors.
    let payload = bytes::Bytes::from(bytes);
    let mut last_err: Option<anyhow::Error> = None;

    for attempt in 0..HTTP_MAX_ATTEMPTS {
        let send_res = client
            .post(endpoint)
            .header("content-type", "application/octet-stream")
            .body(payload.clone())
            .send()
            .await
            .context("enrich HTTP request failed");

        match send_res {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    match resp.bytes().await.context("enrich HTTP body read failed") {
                        Ok(body) => return parse_engine_payload(&body),
                        Err(err) => {
                            last_err = Some(err);
                        }
                    }
                } else if matches!(status.as_u16(), 429 | 502 | 503 | 504) {
                    last_err = Some(anyhow::Error::new(HttpStatusError(status)));
                } else {
                    // Deterministic 4xx / 500 error: do not retry.
                    return Err(anyhow::Error::new(HttpStatusError(status)));
                }
            }
            Err(err) => {
                last_err = Some(err);
            }
        }

        if attempt + 1 < HTTP_MAX_ATTEMPTS {
            let delay_ms = HTTP_RETRY_BACKOFF_MS
                .get(attempt)
                .copied()
                .unwrap_or(1_000);
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("enrich HTTP request failed")))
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

fn new_scratch_tempfile(suffix: &str) -> std::io::Result<tempfile::NamedTempFile> {
    crate::media::new_scratch_tempfile(suffix)
}

/// Wrap raw 16-bit signed little-endian mono PCM samples in a standard 44-byte RIFF/WAV header.
fn pcm16le_mono_to_wav(sample_rate: u32, pcm: &[u8]) -> Result<Vec<u8>> {
    ensure!(!pcm.is_empty(), "ffmpeg produced empty PCM audio");
    let data_len: u32 = u32::try_from(pcm.len())
        .ok()
        .filter(|&n| n <= u32::MAX - 36)
        .ok_or_else(|| anyhow::anyhow!("PCM payload too large for RIFF/WAV header"))?;
    let riff_size: u32 = 36 + data_len;
    let num_channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let block_align: u16 = num_channels * (bits_per_sample / 8);
    let byte_rate: u32 = sample_rate * u32::from(block_align);

    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&num_channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    Ok(wav)
}

fn decode_silk_to_pcm24k_scratch(src: &Path) -> Result<tempfile::NamedTempFile> {
    crate::media::decode_silk_to_pcm24k_scratch(src)
}

async fn read_file_bounded_async(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .await
        .ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    Some(buf)
}

fn write_bytes_to_scratch_file(suffix: &str, bytes: &[u8]) -> Result<tempfile::NamedTempFile> {
    use std::io::Write as _;
    ensure!(
        bytes.len() as u64 <= crate::media::MAX_SCRATCH_OUTPUT_BYTES,
        "scratch payload exceeds limit ({} > {} bytes)",
        bytes.len(),
        crate::media::MAX_SCRATCH_OUTPUT_BYTES
    );
    let mut tmp = new_scratch_tempfile(suffix)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    Ok(tmp)
}

/// Pure-Rust anti-aliased 3:2 polyphase downsampler (24 kHz mono s16le -> 16 kHz mono s16le),
/// eliminating the extra `ffmpeg` subprocess per SILK voice note.
fn resample_pcm24k_to_16k_mono(pcm24: &[u8]) -> Vec<u8> {
    let n = pcm24.len() / 2;
    if n == 0 {
        return Vec::new();
    }
    let sample = |idx: isize| -> i32 {
        let clamped = idx.clamp(0, (n as isize) - 1) as usize;
        i16::from_le_bytes([pcm24[clamped * 2], pcm24[clamped * 2 + 1]]) as i32
    };
    let out_samples = (n * 2).div_ceil(3);
    let mut out = Vec::with_capacity(out_samples * 2);
    for k in 0..out_samples {
        let m = (k / 2) as isize;
        let base = m * 3;
        let val = if k % 2 == 0 {
            // Centered at 3m: 0.25*s[3m-1] + 0.5*s[3m] + 0.25*s[3m+1]
            (sample(base - 1) + 2 * sample(base) + sample(base + 1) + 2) >> 2
        } else {
            // Centered at 3m+1.5: 0.125*s[3m] + 0.375*s[3m+1] + 0.375*s[3m+2] + 0.125*s[3m+3]
            (sample(base) + 3 * sample(base + 1) + 3 * sample(base + 2) + sample(base + 3) + 4) >> 3
        };
        let s16 = val.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        out.extend_from_slice(&s16.to_le_bytes());
    }
    out
}

fn decode_silk_to_wav16k_bytes(src: &Path) -> Result<Vec<u8>> {
    let pcm_tmp = decode_silk_to_pcm24k_scratch(src)?;
    let pcm_len = fs::metadata(pcm_tmp.path())?.len();
    ensure!(
        pcm_len <= crate::media::MAX_SCRATCH_OUTPUT_BYTES,
        "decoded SILK 24kHz PCM exceeds limit ({pcm_len} > {} bytes)",
        crate::media::MAX_SCRATCH_OUTPUT_BYTES
    );
    let pcm24 =
        crate::media::read_file_bounded(pcm_tmp.path(), crate::media::MAX_SCRATCH_OUTPUT_BYTES)
            .context("failed to read decoded SILK 24kHz PCM")?;
    ensure!(!pcm24.is_empty(), "silk-v3-decoder produced empty PCM audio");
    let pcm16 = resample_pcm24k_to_16k_mono(&pcm24);
    pcm16le_mono_to_wav(16_000, &pcm16)
}

fn decode_opus_raw_v1_to_wav16k_bytes(src: &Path) -> Result<Vec<u8>> {
    let raw = crate::media::read_file_bounded(src, MAX_ENRICH_AUDIO_INPUT_BYTES)
        .context("failed to read OPUS_RAW_V1 input")?;
    let ogg_bytes = crate::media::remux_opus_raw_v1_to_ogg(&raw)?;
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-loglevel",
        "error",
        "-f",
        "ogg",
        "-i",
        "pipe:0",
        "-t",
        "600",
        "-ar",
        "16000",
        "-ac",
        "1",
        "-f",
        "s16le",
        "pipe:1",
    ]);
    let out = crate::media::run_command_output_timeout(
        &mut cmd,
        Some(ogg_bytes),
        crate::media::TRANSCODE_TIMEOUT,
    )
    .context("failed to invoke ffmpeg for OPUS_RAW_V1")?;
    ensure!(
        out.status.success(),
        "ffmpeg OPUS_RAW_V1 -> PCM exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    pcm16le_mono_to_wav(16_000, &out.stdout)
}

fn decode_image_to_png_bytes(src: &Path, is_raw_hevc: bool) -> Result<Vec<u8>> {
    let src_len = fs::metadata(src)?.len();
    ensure!(
        src_len <= MAX_ENRICH_MEDIA_BYTES,
        "image input exceeds limit ({src_len} > {MAX_ENRICH_MEDIA_BYTES} bytes)"
    );
    if is_raw_hevc {
        if let Some(resliced) = crate::media::load_resliced_raw_hevc(src)? {
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-loglevel",
                "error",
                "-max_pixels",
                MAX_FFMPEG_IMAGE_PIXELS,
                "-f",
                "hevc",
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-f",
                "image2pipe",
                "-vcodec",
                "png",
                "pipe:1",
            ]);
            let out = crate::media::run_command_output_timeout(
                &mut cmd,
                Some(resliced),
                crate::media::TRANSCODE_TIMEOUT,
            )
            .context("failed to invoke ffmpeg")?;
            ensure!(
                out.status.success(),
                "ffmpeg PNG conversion exited with {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            ensure!(!out.stdout.is_empty(), "ffmpeg produced empty PNG output");
            return Ok(out.stdout);
        }
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-loglevel",
        "error",
        "-max_pixels",
        MAX_FFMPEG_IMAGE_PIXELS,
    ]);
    if is_raw_hevc {
        cmd.args(["-f", "hevc"]);
    }
    cmd.arg("-i").arg(src).args([
        "-frames:v",
        "1",
        "-f",
        "image2pipe",
        "-vcodec",
        "png",
        "pipe:1",
    ]);
    let out = crate::media::run_command_output_timeout(
        &mut cmd,
        None,
        crate::media::TRANSCODE_TIMEOUT,
    )
    .context("failed to invoke ffmpeg")?;
    ensure!(
        out.status.success(),
        "ffmpeg PNG conversion exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    ensure!(!out.stdout.is_empty(), "ffmpeg produced empty PNG output");
    Ok(out.stdout)
}
