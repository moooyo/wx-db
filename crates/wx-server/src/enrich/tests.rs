use super::*;
use crate::{
    db::{AttachmentInput, IngestRecord, MessageInput},
    objects,
};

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
