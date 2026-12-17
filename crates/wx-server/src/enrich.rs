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
use tokio::io::AsyncReadExt;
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

const COMMIT_BATCH_SIZE: usize = 64;
const SEARCH_SYNC_BATCH_THRESHOLD: usize = 256;

enum WorkerResult {
    MissingFile,
    DecodeErr(String),
    EngineOk(String, Option<String>),
    EngineErr(String),
}

type CompletedWork = (String, WorkerResult);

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
pub async fn run_enrich_with_commit<F, Fut>(
    root: &Path,
    opts: &EnrichOptions,
    mut commit: F,
) -> Result<EnrichReport>
where
    F: FnMut(Box<dyn FnOnce(&mut ArchiveDb) -> Result<(EnrichReport, usize)> + Send + 'static>) -> Fut,
    Fut: std::future::Future<Output = Result<(EnrichReport, usize)>>,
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

    while let Some(joined) = runner.next().await {
        match joined {
            Ok(item) => {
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
            Err(_) => {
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

    Ok(report)
}

pub async fn run_enrich_lock_free(root: &Path, opts: &EnrichOptions) -> Result<EnrichReport> {
    let root_buf = root.to_path_buf();
    run_enrich_with_commit(root, opts, move |apply| {
        let root_rw = root_buf.clone();
        async move {
            tokio::task::spawn_blocking(move || -> Result<(EnrichReport, usize)> {
                let mut db = ArchiveDb::open(&root_rw)?;
                apply(&mut db)
            })
            .await
            .context("enrich commit task panicked")?
        }
    })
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
    while let Some(joined) = runner.next().await {
        match joined {
            Ok(item) => completed.push(item),
            Err(_) => report.failed += 1,
        }
    }
    commit_enrich_batch(db, opts, completed, &mut report, true)?;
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
    let has_next_retry_col: bool = if has_attempts_table {
        db.conn()
            .prepare("PRAGMA table_info(enrich_attempts)")
            .and_then(|mut st| {
                let mut rows = st.query([])?;
                while let Some(r) = rows.next()? {
                    if r.get::<_, String>(1)? == "next_retry_ms" {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .unwrap_or(false)
    } else {
        false
    };
    let now = crate::db::now_ms();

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
                if has_next_retry_col {
                    sql.push_str(
                        " AND NOT EXISTS (SELECT 1 FROM enrich_attempts ea \
                           WHERE ea.kind = ?3 AND ea.blob_sha256 = b.sha256 \
                             AND (ea.next_retry_ms = 0 OR ea.next_retry_ms > ?4))",
                    );
                } else {
                    sql.push_str(
                        " AND NOT EXISTS (SELECT 1 FROM enrich_attempts ea \
                           WHERE ea.kind = ?3 AND ea.blob_sha256 = b.sha256)",
                    );
                }
            }
        }
        sql.push_str(" ORDER BY ma.message_id DESC");

        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = if !opts.force && has_attempts_table {
            if has_next_retry_col {
                stmt.query(rusqlite::params![
                    opts.min_bytes as i64,
                    role_filter,
                    opts.kind,
                    now
                ])?
            } else {
                stmt.query(rusqlite::params![
                    opts.min_bytes as i64,
                    role_filter,
                    opts.kind
                ])?
            }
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
                if has_next_retry_col {
                    sql.push_str(
                        " AND NOT EXISTS (SELECT 1 FROM enrich_attempts ea \
                           WHERE ea.kind = ?5 AND ea.blob_sha256 = b.sha256 \
                             AND (ea.next_retry_ms = 0 OR ea.next_retry_ms > ?6))",
                    );
                } else {
                    sql.push_str(
                        " AND NOT EXISTS (SELECT 1 FROM enrich_attempts ea \
                           WHERE ea.kind = ?5 AND ea.blob_sha256 = b.sha256)",
                    );
                }
            }
        }
        if !opts.force && has_attempts_table {
            if has_next_retry_col {
                sql.push_str(" GROUP BY b.sha256 ORDER BY MAX(m.sent_ts) DESC LIMIT ?7");
            } else {
                sql.push_str(" GROUP BY b.sha256 ORDER BY MAX(m.sent_ts) DESC LIMIT ?6");
            }
        } else {
            sql.push_str(" GROUP BY b.sha256 ORDER BY MAX(m.sent_ts) DESC LIMIT ?5");
        }

        let mut stmt = db.conn().prepare(&sql)?;
        if !opts.force && has_attempts_table {
            if has_next_retry_col {
                let rows = stmt.query_map(
                    rusqlite::params![
                        opts.min_bytes as i64,
                        role_filter,
                        opts.since.unwrap_or(0),
                        opts.room.as_deref().unwrap_or(""),
                        opts.kind,
                        now,
                        opts.limit as i64,
                    ],
                    |r| r.get::<_, String>(0),
                )?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            } else {
                let rows = stmt.query_map(
                    rusqlite::params![
                        opts.min_bytes as i64,
                        role_filter,
                        opts.since.unwrap_or(0),
                        opts.room.as_deref().unwrap_or(""),
                        opts.kind,
                        opts.limit as i64,
                    ],
                    |r| r.get::<_, String>(0),
                )?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            }
        } else {
            let rows = stmt.query_map(
                rusqlite::params![
                    opts.min_bytes as i64,
                    role_filter,
                    opts.since.unwrap_or(0),
                    opts.room.as_deref().unwrap_or(""),
                    opts.limit as i64,
                ],
                |r| r.get::<_, String>(0),
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        }
    };

    let mut resolved = Vec::with_capacity(shas.len());
    for sha in shas {
        let path = objects::object_path(db.paths(), &sha)?;
        resolved.push((sha, path));
    }
    Ok(resolved)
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
    join_set: JoinSet<CompletedWork>,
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

    async fn next(&mut self) -> Option<std::result::Result<CompletedWork, tokio::task::JoinError>> {
        let res = self.join_set.join_next().await?;
        self.fill();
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
        if head.starts_with(b"\x02#!SILK_V3") || head.starts_with(b"#!SILK_V3") {
            return DetectedFormat::Silk;
        }
        if crate::media::is_opus_raw_v1_bytes(head) {
            return DetectedFormat::OpusRawV1;
        }
    } else if kind == "ocr" {
        if head.starts_with(&[0x00, 0x00, 0x00, 0x01])
            || (head.len() >= 3 && head[..3] == [0x00, 0x00, 0x01])
        {
            return DetectedFormat::RawHevc;
        }
        if head.len() >= 12
            && &head[4..8] == b"ftyp"
            && matches!(
                &head[8..12],
                b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1"
            )
        {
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
) -> CompletedWork {
    let mut f = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return (sha, WorkerResult::MissingFile),
    };
    let meta = match f.metadata().await {
        Ok(m) if m.is_file() => m,
        _ => return (sha, WorkerResult::MissingFile),
    };
    let mut head = [0u8; 16];
    let mut n = 0usize;
    while n < head.len() {
        match f.read(&mut head[n..]).await {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(err) => {
                return (
                    sha,
                    WorkerResult::DecodeErr(format!("err:read-head:{err}")),
                );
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
            Ok(Err(msg)) => return (sha, WorkerResult::DecodeErr(msg)),
            Err(err) => {
                return (
                    sha,
                    WorkerResult::DecodeErr(format!("err:decode-join:{err}")),
                );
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
        return (sha, outcome);
    }

    let Some(ep) = cfg.endpoint.clone() else {
        return (sha, WorkerResult::EngineErr("err:no engine configured".into()));
    };

    // HTTP `--endpoint` path: normalize directly into in-memory `Vec<u8>` without temp WAV/PNG
    // writes or blocking `std::fs::read` calls on Tokio worker threads.
    let payload: std::result::Result<Vec<u8>, String> = match fmt {
        DetectedFormat::Plain => {
            let mut bytes = Vec::with_capacity((meta.len() as usize).max(n));
            bytes.extend_from_slice(&head[..n]);
            match f.read_to_end(&mut bytes).await {
                Ok(_) => Ok(bytes),
                Err(err) => Err(format!("err:read:{err}")),
            }
        }
        DetectedFormat::RawHevc | DetectedFormat::Heic => {
            drop(f);
            let cached = match cached_webp_derivative_path(&path) {
                Some(cand) => tokio::fs::read(&cand).await.ok(),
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
        Err(msg) => return (sha, WorkerResult::DecodeErr(msg)),
    };

    let outcome = match invoke_http_bytes(&client, &ep, bytes).await {
        Ok((text, segments_json)) => WorkerResult::EngineOk(text, segments_json),
        Err(err) => WorkerResult::EngineErr(format_error_chain(&err)),
    };
    (sha, outcome)
}

fn commit_enrich_batch(
    db: &mut ArchiveDb,
    opts: &EnrichOptions,
    batch: Vec<CompletedWork>,
    report: &mut EnrichReport,
    sync_search: bool,
) -> Result<usize> {
    let mut db_updates: Vec<crate::db::BlobEnrichBatchItem> = Vec::with_capacity(batch.len());
    let mut non_ok_attempts: Vec<(String, String)> = Vec::new();

    for (sha, outcome) in batch {
        match outcome {
            WorkerResult::MissingFile => {
                non_ok_attempts.push((sha, "err:missing_file".into()));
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

    let newly_enriched = db_updates.len();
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

    if sync_search && !opts.no_index && !db_updates.is_empty() {
        let _ = search::sync_dirty(db)?;
    }
    Ok(newly_enriched)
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
                    last_err = Some(anyhow::anyhow!("enrich endpoint returned HTTP {status}"));
                } else {
                    // Deterministic 4xx / 500 error: do not retry.
                    anyhow::bail!("enrich endpoint returned HTTP {status}");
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

fn write_bytes_to_scratch_file(suffix: &str, bytes: &[u8]) -> Result<tempfile::NamedTempFile> {
    use std::io::Write as _;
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
    let pcm24 = fs::read(pcm_tmp.path()).context("failed to read decoded SILK 24kHz PCM")?;
    ensure!(!pcm24.is_empty(), "silk-v3-decoder produced empty PCM audio");
    let pcm16 = resample_pcm24k_to_16k_mono(&pcm24);
    pcm16le_mono_to_wav(16_000, &pcm16)
}

fn decode_opus_raw_v1_to_wav16k_bytes(src: &Path) -> Result<Vec<u8>> {
    let raw = fs::read(src)?;
    let ogg_bytes = crate::media::remux_opus_raw_v1_to_ogg(&raw)?;
    let mut child = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-f",
            "ogg",
            "-i",
            "pipe:0",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("failed to invoke ffmpeg for OPUS_RAW_V1")?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    // Feed stdin on a scoped thread while draining stdout to prevent pipe deadlock on long voices.
    let (write_res, output) = std::thread::scope(|s| {
        let writer = s.spawn(move || {
            let res = std::io::Write::write_all(&mut stdin, &ogg_bytes);
            drop(stdin);
            res
        });
        let out = child.wait_with_output();
        let wres = writer.join();
        (wres, out)
    });
    let out = output.context("failed to wait for ffmpeg")?;
    if let Ok(Err(e)) = write_res {
        if !out.status.success() {
            anyhow::bail!(
                "ffmpeg OPUS_RAW_V1 -> PCM exited with {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        return Err(e).context("failed to write Ogg stream to ffmpeg stdin");
    }
    ensure!(
        out.status.success(),
        "ffmpeg OPUS_RAW_V1 -> PCM exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    pcm16le_mono_to_wav(16_000, &out.stdout)
}

fn decode_image_to_png_bytes(src: &Path, is_raw_hevc: bool) -> Result<Vec<u8>> {
    use std::io::Write as _;
    if is_raw_hevc {
        let mut head = [0u8; 11];
        let head_len = fs::File::open(src)
            .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
            .unwrap_or(0);
        if crate::media::raw_hevc_head_needs_reslice(&head[..head_len]) {
            let raw = fs::read(src)?;
            if let Some(pos) = crate::media::raw_hevc_nal_offset(&raw).filter(|&p| p > 0) {
                let mut child = Command::new("ffmpeg")
                    .args([
                        "-loglevel",
                        "error",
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
                    ])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .context("failed to invoke ffmpeg")?;
                let mut stdin = child.stdin.take();
                let payload = &raw[pos..];
                let out = std::thread::scope(|s| -> Result<std::process::Output> {
                    let writer = s.spawn(move || {
                        if let Some(mut w) = stdin.take() {
                            let _ = w.write_all(payload);
                        }
                    });
                    let out = child
                        .wait_with_output()
                        .context("failed to wait for ffmpeg")?;
                    let _ = writer.join();
                    Ok(out)
                })?;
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
    }
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-loglevel", "error"]);
    if is_raw_hevc {
        cmd.args(["-f", "hevc"]);
    }
    let out = cmd
        .arg("-i")
        .arg(src)
        .args([
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "pipe:1",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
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

        // Verify no out-of-band `local_state.json` file is created (state lives in SQLite `local_ops`).
        assert!(
            !ro.paths().local_state_path().exists(),
            "local state must live in SQLite local_ops, not local_state.json"
        );
        Ok(())
    }

    #[test]
    fn resample_pcm24k_to_16k_mono_preserves_dc_and_length_ratio() {
        let mut pcm24 = Vec::with_capacity(2400 * 2);
        for _ in 0..2400 {
            pcm24.extend_from_slice(&1000i16.to_le_bytes());
        }
        let pcm16 = resample_pcm24k_to_16k_mono(&pcm24);
        assert_eq!(pcm16.len(), 1600 * 2);
        for chunk in pcm16.as_chunks::<2>().0 {
            let s = i16::from_le_bytes(*chunk);
            assert_eq!(s, 1000);
        }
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
                "PRAGMA user_version = 0;
                 DROP TABLE index_append;
                 DROP TABLE index_rebuild_changes;
                 DROP TABLE index_rebuild;
                 ALTER TABLE articles ADD COLUMN assets_json TEXT;
                 ALTER TABLE articles ADD COLUMN tags_json TEXT;
                 ALTER TABLE moments ADD COLUMN tags_json TEXT;
                 ALTER TABLE messages ADD COLUMN tags_json TEXT;
                 DROP TABLE enrich_attempts;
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

    #[test]
    fn pcm16le_mono_to_wav_builds_valid_44_byte_header() -> Result<()> {
        let pcm = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06];
        let wav = pcm16le_mono_to_wav(16_000, &pcm)?;
        assert_eq!(wav.len(), 44 + pcm.len());
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + 6);
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000);
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 6);
        assert_eq!(&wav[44..], &pcm);
        assert!(pcm16le_mono_to_wav(16_000, &[]).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn http_enrich_retries_transient_errors_and_preserves_error_chain() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // 1. Mock server that drops the first connection, returns 503 on the second, and succeeds
        //    on the third (testing both transport-level and 5xx transient retry).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let n = hits_srv.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    // Abrupt close before response (simulates sidecar restart / stale keep-alive).
                    drop(sock);
                    continue;
                }
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                if n == 2 {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                } else {
                    let body = "{\"text\":\"瞬时重试恢复\"}";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        let (text, _) = invoke_http_bytes(&client, &format!("http://{addr}/ocr"), b"img".to_vec())
            .await?;
        assert_eq!(text, "瞬时重试恢复");
        assert_eq!(hits.load(Ordering::SeqCst), 3);

        // 2. Deterministic HTTP 500 must NOT retry (only 1 hit).
        let listener500 = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr500 = listener500.local_addr()?;
        let hits500 = Arc::new(AtomicUsize::new(0));
        let hits500_srv = Arc::clone(&hits500);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener500.accept().await {
                hits500_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        let err500 = invoke_http_bytes(&client, &format!("http://{addr500}/ocr"), b"bad".to_vec())
            .await
            .unwrap_err();
        assert_eq!(hits500.load(Ordering::SeqCst), 1);
        assert!(format_error_chain(&err500).contains("500"));

        // 3. Unreachable port preserves full error chain (not bare `err:enrich HTTP request failed`).
        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let dead_addr = dead_listener.local_addr()?;
        drop(dead_listener);
        let err_conn = invoke_http_bytes(&client, &format!("http://{dead_addr}/ocr"), b"x".to_vec())
            .await
            .unwrap_err();
        let chain = format_error_chain(&err_conn);
        assert!(
            chain.starts_with("err:enrich HTTP request failed: "),
            "expected full cause chain, got: {chain}"
        );
        assert!(
            chain.len() > "err:enrich HTTP request failed: ".len() + 10,
            "expected underlying transport cause in: {chain}"
        );
        Ok(())
    }

    #[test]
    fn missing_file_attempt_is_recorded_to_prevent_infinite_rescan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "self_acc")?;
        let sha = crate::objects::sha256_bytes(b"ghost-image-payload");
        db.conn().execute(
            "INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
             VALUES (?1, 20000, 'image/jpeg', 'image', 'present', 1000)",
            [&sha],
        )?;
        db.conn().execute(
            "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
             VALUES ('srv:r:1', 'r', 'alice', 3, 0, 1000, 1, 0, 0, '', '{}', 1000)",
            [],
        )?;
        let mid: i64 = db
            .conn()
            .query_row("SELECT id FROM messages WHERE msg_key = 'srv:r:1'", [], |r| r.get(0))?;
        db.conn().execute(
            "INSERT INTO message_attachments (message_id, slot, role, quality, blob_sha256)
             VALUES (?1, 'main', 'image', 'original', ?2)",
            rusqlite::params![mid, &sha],
        )?;

        let opts = EnrichOptions {
            kind: "ocr".into(),
            cmd: None,
            endpoint: None,
            model: "test-ocr".into(),
            since: None,
            room: None,
            limit: 10,
            force: false,
            retry_errors: false,
            retry_stale_empty: false,
            min_bytes: 0,
            concurrency: 1,
            no_index: true,
        };
        let cands_before = select_candidates(&db, &opts)?;
        assert_eq!(cands_before.len(), 1);

        let mut report = EnrichReport::default();
        commit_enrich_batch(
            &mut db,
            &opts,
            vec![(sha.clone(), WorkerResult::MissingFile)],
            &mut report,
            false,
        )?;
        assert_eq!(report.failed, 1);

        let cands_after = select_candidates(&db, &opts)?;
        assert!(
            cands_after.is_empty(),
            "missing file must be recorded in enrich_attempts instead of looping forever"
        );
        Ok(())
    }

    #[test]
    fn resolve_enrich_endpoint_appends_kind_path_for_base_url() {
        assert_eq!(
            resolve_enrich_endpoint("http://wx-db-enrich:8788", "ocr"),
            "http://wx-db-enrich:8788/ocr"
        );
        assert_eq!(
            resolve_enrich_endpoint("http://wx-db-enrich:8788/", "transcript"),
            "http://wx-db-enrich:8788/transcribe"
        );
        assert_eq!(
            resolve_enrich_endpoint("http://wx-db-enrich:8788/ocr", "ocr"),
            "http://wx-db-enrich:8788/ocr"
        );
        assert_eq!(
            resolve_enrich_endpoint("http://custom.local:9000/v1/speech", "transcript"),
            "http://custom.local:9000/v1/speech"
        );
    }
}
