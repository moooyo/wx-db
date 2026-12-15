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

pub async fn run_enrich(db: &mut ArchiveDb, opts: &EnrichOptions) -> Result<EnrichReport> {
    ensure!(
        matches!(opts.kind.as_str(), "ocr" | "transcript"),
        "--kind must be 'ocr' or 'transcript'"
    );
    ensure!(
        opts.cmd.is_some() || opts.endpoint.is_some(),
        "specify either --cmd <command-template-with-{{file}}> or --endpoint <http-url>"
    );

    let role_filter = if opts.kind == "ocr" { "image" } else { "voice" };
    let null_col = if opts.kind == "ocr" {
        "b.ocr_text"
    } else {
        "b.transcript_text"
    };

    let mut state = db.load_local_state()?;
    let candidates: Vec<String> = if opts.since.is_none() && opts.room.is_none() {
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
        }
        sql.push_str(" ORDER BY ma.message_id DESC");

        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params![opts.min_bytes as i64, role_filter])?;
        let mut seen = HashSet::with_capacity(opts.limit.min(1024));
        let mut out = Vec::with_capacity(opts.limit.min(1024));
        while let Some(r) = rows.next()? {
            let sha: String = r.get(0)?;
            if !seen.insert(sha.clone()) {
                continue;
            }
            let attempt_key = format!("{}:{sha}", opts.kind);
            if !opts.force && state.enrich_attempts.contains_key(&attempt_key) {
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
        }
        sql.push_str(" GROUP BY b.sha256 ORDER BY MAX(m.sent_ts) DESC");

        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params![
            opts.min_bytes as i64,
            role_filter,
            opts.since.unwrap_or(0),
            opts.room.as_deref().unwrap_or(""),
        ])?;
        let mut out = Vec::with_capacity(opts.limit.min(1024));
        while let Some(r) = rows.next()? {
            let sha: String = r.get(0)?;
            let attempt_key = format!("{}:{sha}", opts.kind);
            if !opts.force && state.enrich_attempts.contains_key(&attempt_key) {
                continue;
            }
            out.push(sha);
            if out.len() >= opts.limit {
                break;
            }
        }
        out
    };

    let concurrency = opts.concurrency.clamp(1, 32);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .pool_max_idle_per_host(concurrency.max(8))
        .build()?;
    let mut report = EnrichReport::default();

    enum WorkerResult {
        MissingFile,
        DecodeErr(String),
        EngineOk(String, Option<String>),
        EngineErr(String),
    }

    let sem = Arc::new(Semaphore::new(concurrency));
    let mut join_set: JoinSet<(String, String, WorkerResult)> = JoinSet::new();

    for sha in candidates {
        let attempt_key = format!("{}:{sha}", opts.kind);
        let path = objects::object_path(db.paths(), &sha)?;
        report.scanned += 1;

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
                    } else if decode_kind == "ocr" && is_hevc_or_heic(&decode_path) {
                        match decode_image_to_png(&decode_path) {
                            Ok(tmp) => {
                                let p = tmp.path().to_path_buf();
                                Ok((p, Some(tmp)))
                            }
                            Err(err) => Err(format!("err:img-decode:{err}")),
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

    while let Some(joined) = join_set.join_next().await {
        let (sha, attempt_key, outcome) = match joined {
            Ok(v) => v,
            Err(_) => {
                report.failed += 1;
                continue;
            }
        };
        match outcome {
            WorkerResult::MissingFile => {
                report.failed += 1;
            }
            WorkerResult::DecodeErr(msg) | WorkerResult::EngineErr(msg) => {
                state.enrich_attempts.insert(attempt_key, msg);
                report.failed += 1;
            }
            WorkerResult::EngineOk(text, segments_json) => {
                let clean = text.trim();
                if clean.is_empty() {
                    state.enrich_attempts.insert(attempt_key, "empty".into());
                    report.skipped_empty += 1;
                    continue;
                }
                let affected = if opts.kind == "ocr" {
                    db.update_blob_enrichment(&sha, Some(clean), None, None, Some(&opts.model))?
                } else {
                    db.update_blob_enrichment(
                        &sha,
                        None,
                        Some(clean),
                        segments_json.as_deref(),
                        Some(&opts.model),
                    )?
                };
                state.enrich_attempts.insert(attempt_key, "ok".into());
                report.enriched += 1;
                report.messages_reindexed += affected;
            }
        }
    }

    db.save_local_state(&state)?;
    let _ = search::sync_dirty(db)?;
    Ok(report)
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
