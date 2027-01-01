use std::{collections::HashMap, fs, path::PathBuf};

use anyhow::{bail, Result};

use super::index::{atomic_swap_symlink, live_rebuild_through, load_message_docs_by_ids};
use super::*;
use crate::{
    db::{ArchiveDb, IngestRecord, MessageInput},
    lexical::{Lexical, LexicalReadOnly},
};

fn message(id: i64, text: &str) -> IngestRecord {
    IngestRecord::Message(MessageInput {
        msg_key: format!("srv:room:{id}"),
        source_key: None,
        room_id: "room".into(),
        sender: "alice".into(),
        server_id: Some(id),
        msg_type: 1,
        sub_type: 0,
        sent_ts: id,
        sort_seq: id,
        outgoing: false,
        recalled: false,
        text: text.into(),
        reply_to_key: None,
        forwarded_json: None,
        recall_target_server_id: None,
        raw_json: "{}".into(),
        attachments: vec![],
    })
}

fn hit_count(db: &ArchiveDb, text: &str) -> Result<usize> {
    Ok(search_messages(
        db,
        &MessageSearchQuery {
            text: text.into(),
            skip_facets: true,
            ..Default::default()
        },
    )?
    .total)
}

#[test]
fn routine_sync_leaves_larger_merges_for_explicit_maintenance() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "owner")?;
    for batch in 0..32 {
        let records: Vec<_> = (1..=40)
            .map(|n| message(batch * 40 + n, "compaction probe"))
            .collect();
        db.ingest_batch(&records)?;
        assert_eq!(sync_dirty(&db)?, 40);
    }
    assert!(!has_pending_messages(&db)?);
    let index = resolve_active_dir(db.paths())?.join("messages");
    let segment_count = || -> Result<usize> {
        Ok(tantivy::Index::open_in_dir(&index)?.searchable_segment_metas()?.len())
    };
    let epoch = &db.meta().archive_uid;
    let sequence = LexicalReadOnly::open(&index, epoch)?.seq();
    assert_eq!(segment_count()?, 32);
    assert_eq!(hit_count(&db, "compaction")?, 1_280);
    assert_eq!(compact_message_index(&db)?, 32);
    assert_eq!(segment_count()?, 1);
    assert_eq!(LexicalReadOnly::open(&index, epoch)?.seq(), sequence);
    assert_eq!(hit_count(&db, "compaction")?, 1_280);
    assert_eq!(compact_message_index(&db)?, 0);
    Ok(())
}

#[test]
fn appends_use_one_cursor_and_replay_after_a_committed_index_write() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "owner")?;
    db.ingest_batch(&[message(1, "alpha"), message(2, "beta")])?;
    db.ingest_batch(&[message(3, "gamma")])?;
    let dirty: i64 = db
        .conn()
        .query_row("SELECT count(*) FROM index_dirty", [], |r| r.get(0))?;
    let first: i64 = db
        .conn()
        .query_row("SELECT first_id FROM index_append", [], |r| r.get(0))?;
    assert_eq!((dirty, first), (0, 1));
    db.set_annotation("message", 1, None, Some(&["blue".into()]))?;
    assert_eq!(db.status_summary()?.index_dirty, 3);

    let target = ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
    {
        let mut idx =
            Lexical::open_incremental(&target.join("messages"), &db.meta().archive_uid)?;
        let docs = load_message_docs_by_ids(&db, &[1])?;
        // Simulate interruption after the first index commit but before the SQLite cursor update.
        idx.apply(std::slice::from_ref(&docs[&1]), &[], 1)?;
    }
    drop(db);
    let db = ArchiveDb::open(dir.path())?;
    assert!(has_pending_messages(&db)?);
    assert_eq!(sync_dirty(&db)?, 3);
    assert_eq!(hit_count(&db, "alpha")?, 1);
    assert_eq!(hit_count(&db, "blue")?, 1);
    assert_eq!(hit_count(&db, "gamma")?, 1);
    assert!(!has_pending_messages(&db)?);
    Ok(())
}

#[test]
fn appended_messages_survive_rowid_reuse_and_staged_rebuild() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "owner")?;
    db.ingest_batch(&[message(1, "discarded")])?;
    sync_dirty(&db)?;
    db.purge_record("message", 1, false, false)?;
    db.ingest_batch(&[message(2, "replacement")])?;
    // SQLite reuses the deleted maximum ID; process its earlier delete and append together.
    assert_eq!(db.get_message_by_id(1)?.unwrap().server_id, Some(2));
    assert_eq!(sync_dirty(&db)?, 1);
    assert_eq!(hit_count(&db, "discarded")?, 0);
    assert_eq!(hit_count(&db, "replacement")?, 1);
    let session = rebuild_begin(&db)?;
    drop(db);

    let stage = session.stage()?;
    let mut db = ArchiveDb::open(dir.path())?;
    db.ingest_batch(&[message(3, "arrived")])?;
    // The live flush clears its cursor while the staged index is still waiting to publish.
    sync_dirty(&db)?;
    let report = rebuild_finalize_commit(&db, stage)?;
    assert_eq!(report.messages_indexed, 2);
    assert_eq!(hit_count(&db, "arrived")?, 1);
    assert!(!has_pending_messages(&db)?);
    Ok(())
}

#[test]
fn staged_rebuild_preserves_deletes_already_published_to_live_index() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "owner")?;
    db.ingest_batch(&[
        message(1, "purgeprobe"),
        message(2, "pendingpurge"),
        message(3, "keep"),
    ])?;
    sync_dirty(&db)?;
    let stage = rebuild_begin(&db)?.stage()?;

    db.purge_record("message", 1, true, false)?;
    sync_dirty(&db)?;
    assert_eq!(hit_count(&db, "purgeprobe")?, 0);
    assert!(!has_pending_messages(&db)?);
    db.purge_record("message", 2, true, false)?;
    assert!(has_pending_messages(&db)?);

    assert_eq!(rebuild_finalize_commit(&db, stage)?.messages_indexed, 1);
    assert_eq!(hit_count(&db, "purgeprobe")?, 0);
    assert_eq!(hit_count(&db, "pendingpurge")?, 0);
    assert_eq!(hit_count(&db, "keep")?, 1);
    assert!(!has_pending_messages(&db)?);
    Ok(())
}

#[test]
fn staged_rebuild_replays_enrichment_without_a_message_timestamp_change() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "owner")?;
    db.conn().execute_batch(
        "INSERT INTO messages (id, msg_key, room_id, sender, msg_type, sent_ts,
                               sort_seq, raw_json, updated_ms)
         VALUES (1, 'sample', 'room', 'sender', 34, 1, 1, '', 1);
         INSERT INTO blobs (sha256, bytes, transcript_text, first_seen_ms)
         VALUES ('blob', 1, 'original', 1);
         INSERT INTO message_attachments (message_id, slot, role, blob_sha256)
         VALUES (1, 'voice', 'voice', 'blob');",
    )?;
    rebuild(&db)?;
    let stage = rebuild_begin(&db)?.stage()?;

    assert_eq!(
        db.update_blob_enrichment("blob", None, Some("revised"), None, None)?,
        1
    );
    sync_dirty(&db)?;
    assert!(!has_pending_messages(&db)?);
    assert_eq!(hit_count(&db, "revised")?, 1);

    assert_eq!(rebuild_finalize_commit(&db, stage)?.messages_indexed, 1);
    assert_eq!(hit_count(&db, "original")?, 0);
    assert_eq!(hit_count(&db, "revised")?, 1);
    Ok(())
}

#[test]
fn staged_rebuild_replays_appends_into_gaps_below_the_scan_frontier() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "owner")?;
    db.ingest_batch(&[message(1, "keep"), message(2, "gap"), message(3, "tail")])?;
    db.purge_record("message", 2, true, false)?;
    sync_dirty(&db)?;
    let stage = rebuild_begin(&db)?.stage()?;

    db.purge_record("message", 3, true, false)?;
    sync_dirty(&db)?;
    db.ingest_batch(&[message(4, "replacement")])?;
    assert_eq!(db.get_message_by_id(2)?.unwrap().server_id, Some(4));
    sync_dirty(&db)?;
    assert!(!has_pending_messages(&db)?);

    assert_eq!(rebuild_finalize_commit(&db, stage)?.messages_indexed, 2);
    assert_eq!(hit_count(&db, "replacement")?, 1);
    assert_eq!(hit_count(&db, "tail")?, 0);
    Ok(())
}

#[test]
fn abandoned_rebuild_releases_its_lease_and_live_flush_discards_tracking() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "owner")?;
    db.ingest_batch(&[message(1, "keep"), message(2, "discard")])?;
    sync_dirty(&db)?;
    let stage = rebuild_begin(&db)?.stage()?;
    let staging = stage.0.staging.path().to_path_buf();
    assert!(rebuild_begin(&db).is_err());
    assert!(rebuild(&db).is_err());
    db.purge_record("message", 2, true, false)?;
    sync_dirty(&db)?;
    assert_eq!(live_rebuild_through(&db)?, Some(2));

    drop(stage);
    assert!(!staging.exists());
    db.set_annotation("message", 1, Some(Some("change")), None)?;
    assert_eq!(sync_dirty(&db)?, 1);
    let tracking_rows: i64 = db.conn().query_row(
        "SELECT (SELECT COUNT(*) FROM index_rebuild) + (SELECT COUNT(*) FROM index_rebuild_changes)",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(tracking_rows, 0);
    assert_eq!(hit_count(&db, "change")?, 1);
    assert_eq!(
        rebuild_finalize_commit(&db, rebuild_begin(&db)?.stage()?)?.messages_indexed,
        1
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn rebuild_retry_reclaims_abandoned_generations_before_staging() -> Result<()> {
    use std::{os::unix::process::ExitStatusExt, process::Command};

    const ROOT: &str = "WX_DB_TEST_INTERRUPTED_REBUILD_ROOT";
    const PUBLISHED: &str = "WX_DB_TEST_INTERRUPTED_REBUILD_PUBLISHED";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = PathBuf::from(root);
        let session = rebuild_begin(&ArchiveDb::open(&root)?)?;
        let staged = session.stage()?;
        let staging = staged.0.staging.path();
        fs::write(
            root.join("interrupted-generation"),
            staging.file_name().unwrap().to_string_lossy().as_bytes(),
        )?;
        let db = ArchiveDb::open(&root)?;
        if std::env::var_os(PUBLISHED).is_some() {
            // Stop after the atomic switch but before clearing queues and old generations.
            // Use an absolute target to exercise both forms of the active link.
            atomic_swap_symlink(&db.paths().tantivy_link(), staging)?;
        }
        Command::new("kill")
            .args(["-KILL", &std::process::id().to_string()])
            .status()?;
        bail!("test process was not killed");
    }

    for published in [false, true] {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        db.ingest_batch(&[message(1, "visible")])?;
        sync_dirty(&db)?;
        let original = resolve_active_dir(db.paths())?;
        let unrelated = db.paths().views_dir().join("unrelated");
        fs::create_dir(&unrelated)?;
        db.ingest_batch(&[message(2, "queued")])?;
        drop(db);

        let mut child = Command::new(std::env::current_exe()?);
        child.args([
            "--exact",
            "search::tests::rebuild_retry_reclaims_abandoned_generations_before_staging",
        ]);
        child.env(ROOT, dir.path()).env_remove(PUBLISHED);
        if published {
            child.env(PUBLISHED, "1");
        }
        assert_eq!(child.status()?.signal(), Some(9));

        let db = ArchiveDb::open(dir.path())?;
        let active = resolve_active_dir(db.paths())?;
        assert_eq!(active != original, published);
        let generation = fs::read_to_string(dir.path().join("interrupted-generation"))?;
        let staged = db.paths().views_dir().join(generation);
        let stale = if published { original } else { staged };
        assert!(stale.join("messages/meta.json").is_file());
        assert_eq!(hit_count(&db, "visible")?, 1);
        assert!(has_pending_messages(&db)?);

        let retry = rebuild_begin(&db)?;
        assert!(
            !stale.exists(),
            "unreferenced generation survived retry setup"
        );
        assert_eq!(resolve_active_dir(db.paths())?, active);
        assert!(unrelated.is_dir());
        assert_eq!(hit_count(&db, "visible")?, 1);
        assert_eq!(hit_count(&db, "queued")?, usize::from(published));
        assert!(has_pending_messages(&db)?);
        assert_eq!(
            rebuild_finalize_commit(&db, retry.stage()?)?.messages_indexed,
            2
        );
        assert_eq!(hit_count(&db, "visible")?, 1);
        assert_eq!(hit_count(&db, "queued")?, 1);
        assert!(!has_pending_messages(&db)?);
    }
    Ok(())
}

#[test]
fn rebuild_lock_free_streams_readonly_and_swaps_atomically() -> Result<()> {
    let dir = tempfile::tempdir()?;
    {
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        db.ingest_batch(&[message(1, "lock_free_rebuild_probe")])?;
    }

    let rep = rebuild_lock_free(dir.path())?;
    assert_eq!(rep.messages_indexed, 1);

    let ro = ArchiveDb::open_readonly(dir.path())?;
    let dirty_left: i64 =
        ro.conn()
            .query_row("SELECT COUNT(*) FROM index_dirty", [], |r| r.get(0))?;
    assert_eq!(dirty_left, 0);

    let reader = SearchReader::open(ro.paths(), &ro.meta().archive_uid)?;
    let res = reader.search_messages(
        &ro,
        &MessageSearchQuery {
            text: "lock_free_rebuild_probe".into(),
            limit: 10,
            ..Default::default()
        },
    )?;
    assert_eq!(res.total, 1);
    Ok(())
}

#[test]
fn publish_rebuild_retains_superseded_generation_until_next_rebuild() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "owner")?;
    db.ingest_batch(&[message(1, "generation_probe")])?;
    sync_dirty(&db)?;
    let gen1 = fs::canonicalize(resolve_active_dir(db.paths())?)?;

    let stage = rebuild_begin(&db)?.stage()?;
    // Simulate an older stale generation created before publication.
    let stale = db.paths().views_dir().join("tantivy-stale-old");
    fs::create_dir_all(&stale)?;

    rebuild_finalize_commit(&db, stage)?;
    let gen2 = fs::canonicalize(resolve_active_dir(db.paths())?)?;
    assert_ne!(gen1, gen2);
    // The older stale generation is removed, while the just-superseded generation stays openable
    // for concurrent readers that resolved the symlink right before the swap.
    assert!(!stale.exists());
    assert!(gen1.is_dir());
    let old_reader = LexicalReadOnly::open(&gen1.join("messages"), &db.meta().archive_uid)?;
    assert_eq!(old_reader.num_docs(), 1);
    drop(old_reader);

    // The next rebuild reclaims the retained superseded generation before staging.
    let next = rebuild_begin(&db)?;
    assert!(!gen1.exists());
    assert!(gen2.is_dir());
    rebuild_finalize_commit(&db, next.stage()?)?;
    assert!(gen2.is_dir());
    Ok(())
}

#[test]
fn pure_appends_skip_delete_term_and_stay_duplicate_free_under_replay() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "owner")?;
    db.ingest_batch(&[message(1, "append_one"), message(2, "append_two")])?;
    assert_eq!(sync_dirty(&db)?, 2);

    let active = resolve_active_dir(db.paths())?;
    {
        let writer =
            Lexical::open_incremental(&active.join("messages"), &db.meta().archive_uid)?;
        assert_eq!(writer.max_root_key(), Some(2));
    }

    // Pure append strictly above max_root_key (index_dirty is empty).
    db.ingest_batch(&[message(3, "append_three"), message(4, "append_four")])?;
    let dirty_before: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM index_dirty", [], |r| r.get(0))?;
    assert_eq!(dirty_before, 0);
    assert_eq!(sync_dirty(&db)?, 2);
    {
        let writer =
            Lexical::open_incremental(&active.join("messages"), &db.meta().archive_uid)?;
        assert_eq!(writer.max_root_key(), Some(4));
    }

    // Simulate crash replay: Tantivy already committed IDs 3..=4, SQLite cursor was not
    // advanced, and a brand-new ID 5 also arrived. Replay must stay duplicate-free.
    db.ingest_batch(&[message(5, "append_five")])?;
    db.conn()
        .execute("UPDATE index_append SET first_id = 3 WHERE singleton = 1", [])?;
    assert_eq!(sync_dirty(&db)?, 3);

    let ro = LexicalReadOnly::open(&active.join("messages"), &db.meta().archive_uid)?;
    assert_eq!(ro.num_docs(), 5);
    for term in [
        "append_one",
        "append_two",
        "append_three",
        "append_four",
        "append_five",
    ] {
        assert_eq!(hit_count(&db, term)?, 1, "expected 1 hit for {term}");
    }
    Ok(())
}

#[test]
fn complete_ord_maps_do_not_trigger_redundant_full_fallback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "owner")?;
    db.ingest_batch(&[message(1, "ord_guard_probe")])?;
    sync_dirty(&db)?;

    let reader = SearchReader::open(db.paths(), &db.meta().archive_uid)?;
    let q = MessageSearchQuery {
        text: "ord_guard_probe".into(),
        limit: 10,
        ..Default::default()
    };

    // Incomplete empty maps trigger the full fallback once.
    let incomplete = OrdMaps {
        room_map: HashMap::new(),
        sender_map: HashMap::new(),
        is_complete: false,
    };
    let mut incomplete_fallbacks = 0usize;
    let _ = reader.search_messages_with_maps(
        &db,
        &q,
        Some(&incomplete),
        Some(&mut |_| incomplete_fallbacks += 1),
    )?;
    assert_eq!(incomplete_fallbacks, 1);

    // Complete maps with a missing (e.g. transiently purged) ordinal must NOT rescan messages.
    let complete = OrdMaps {
        room_map: HashMap::new(),
        sender_map: HashMap::new(),
        is_complete: true,
    };
    let mut complete_fallbacks = 0usize;
    let _ = reader.search_messages_with_maps(
        &db,
        &q,
        Some(&complete),
        Some(&mut |_| complete_fallbacks += 1),
    )?;
    assert_eq!(complete_fallbacks, 0);
    Ok(())
}

#[test]
fn smart_search_fallback_and_fts5_parity_across_messages_articles_and_moments() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "smart-parity")?;
    db.ingest_batch(&[
        message(101, "报销发票原件"),
        message(102, "报销的发票已经发邮箱了"),
        message(103, "身份证原件照片在这里"),
        IngestRecord::Article(wx_protocol::ArticleInput {
            canonical_key: "mp:test:1:1".into(),
            publisher_id: "pub1".into(),
            publisher_name: Some("科技周刊".into()),
            title: Some("开源软件归档指南".into()),
            author: None,
            published_ts: Some(1_700_000_400),
            canonical_url: "https://mp.weixin.qq.com/s/test1".into(),
            capture_state: "complete".into(),
            html_sha256: None,
            body_text: "关于报销的发票与身份证扫描件的长期保存建议。".into(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Moment(wx_protocol::MomentInput {
            tid: "mom1".into(),
            author: "alice".into(),
            posted_ts: 1_700_000_500,
            text: "今天去星巴克喝咖啡，顺手整理报销的发票。".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: None,
            likes_json: None,
            comments_json: None,
            raw_xml: String::new(),
        }),
    ])?;
    sync_dirty(&db)?;
    let reader = SearchReader::open(db.paths(), &db.meta().archive_uid)?;

    // Messages: primary Smart matches both exact & inserted char, exact ranked first, non-empty spans.
    let msg_q = MessageSearchQuery {
        text: "报销发票".into(),
        limit: 10,
        relevance: true,
        mode: SearchMode::Smart,
        ..Default::default()
    };
    let mres = reader.search_messages(&db, &msg_q)?;
    assert_eq!(mres.total, 2);
    assert!(!mres.fallback);
    assert_eq!(mres.hits[0].msg_key, "srv:room:101");
    assert_eq!(mres.hits[1].msg_key, "srv:room:102");
    assert!(!mres.hits[1].snippets[0].spans.is_empty());
    assert_eq!(reader.count_messages(&msg_q)?, 2);

    // Messages: zero-hit 3-char typo (`身分证`) automatically triggers fallback and matches `count_messages`.
    let fb_q = MessageSearchQuery {
        text: "身分证".into(),
        limit: 10,
        relevance: true,
        mode: SearchMode::Smart,
        ..Default::default()
    };
    let fb_res = reader.search_messages(&db, &fb_q)?;
    assert_eq!(fb_res.total, 1);
    assert!(fb_res.fallback);
    assert_eq!(fb_res.hits[0].msg_key, "srv:room:103");
    assert_eq!(reader.count_messages(&fb_q)?, 1);

    // Quoted typo must NOT trigger fallback.
    let quoted_typo = reader.search_messages(
        &db,
        &MessageSearchQuery {
            text: "\"身分证\"".into(),
            limit: 10,
            mode: SearchMode::Smart,
            ..Default::default()
        },
    )?;
    assert_eq!(quoted_typo.total, 0);
    assert!(!quoted_typo.fallback);

    // Articles FTS5 Smart: S/T folding, inserted char, fallback typo, and punctuation safety.
    let art_st = search_articles(
        &db,
        &ArticleSearchQuery {
            text: "軟件".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        },
    )?;
    assert_eq!(art_st.total, 1);
    assert!(!art_st.fallback);

    let art_ins = search_articles(
        &db,
        &ArticleSearchQuery {
            text: "报销发票？".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        },
    )?;
    assert_eq!(art_ins.total, 1);
    assert!(!art_ins.hits[0].snippets.is_empty());

    let art_fb_q = ArticleSearchQuery {
        text: "身分证".into(),
        limit: 10,
        relevance: true,
        mode: SearchMode::Smart,
        ..Default::default()
    };
    let art_fb = search_articles(&db, &art_fb_q)?;
    assert_eq!(art_fb.total, 1);
    assert!(art_fb.fallback);
    assert_eq!(count_articles_fts(&db, &art_fb_q)?, 1);

    // Moments FTS5 Smart: inserted char + fallback typo (`星吧克` -> `星巴克`).
    let mom_fb_q = MomentSearchQuery {
        text: "星吧克".into(),
        limit: 10,
        relevance: true,
        mode: SearchMode::Smart,
        ..Default::default()
    };
    let mom_fb = search_moments_query(&db, &mom_fb_q)?;
    assert_eq!(mom_fb.total, 1);
    assert!(mom_fb.fallback);
    assert_eq!(count_moments_fts(&db, &mom_fb_q)?, 1);

    Ok(())
}

#[test]
fn search_day_facets_timezone_shift_and_disjunctive_tantivy_and_sqlite_fallback() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "day-facets")?;

    let make_msg = |id: i64, room: &str, sender: &str, ts: i64, text: &str| {
        IngestRecord::Message(MessageInput {
            msg_key: format!("srv:{room}:{id}"),
            source_key: None,
            room_id: room.into(),
            sender: sender.into(),
            server_id: Some(id),
            msg_type: 1,
            sub_type: 0,
            sent_ts: ts,
            sort_seq: id,
            outgoing: false,
            recalled: false,
            text: text.into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        })
    };

    // 2026-03-31 20:00:00 UTC -> UTC+8: 2026-04-01, UTC-5: 2026-03-31
    let ts_mar31_20utc: i64 = 1_774_987_200;
    // 2026-04-01 01:00:00 UTC -> UTC+8: 2026-04-01, UTC-5: 2026-03-31
    let ts_apr01_01utc: i64 = 1_775_005_200;
    // 2026-04-02 10:00:00 UTC -> 2026-04-02 in UTC, UTC+8, and UTC-5
    let ts_apr02_10utc: i64 = 1_775_124_000;
    // 2026-04-03 10:00:00 UTC (other room, must be excluded when room="room_a")
    let ts_apr03_10utc: i64 = 1_775_210_400;

    db.ingest_batch(&[
        make_msg(1, "room_a", "alice", ts_mar31_20utc, "季度预算讨论"),
        make_msg(2, "room_a", "bob", ts_apr01_01utc, "季度预算确认"),
        make_msg(3, "room_a", "alice", ts_apr02_10utc, "季度预算归档"),
        make_msg(4, "room_b", "alice", ts_apr03_10utc, "季度预算其他群"),
    ])?;
    for id in [1i64, 2, 3] {
        db.set_annotation("message", id, None, Some(&["finance".into()]))?;
    }

    let expected_utc_day = BTreeMap::from([
        ("2026-03-31".to_string(), 1),
        ("2026-04-01".to_string(), 1),
        ("2026-04-02".to_string(), 1),
    ]);
    let expected_utc_month =
        BTreeMap::from([("2026-03".to_string(), 1), ("2026-04".to_string(), 2)]);
    let expected_plus8_day = BTreeMap::from([
        ("2026-04-01".to_string(), 2),
        ("2026-04-02".to_string(), 1),
    ]);
    let expected_plus8_month = BTreeMap::from([("2026-04".to_string(), 3)]);
    let expected_minus5_day = BTreeMap::from([
        ("2026-03-31".to_string(), 2),
        ("2026-04-02".to_string(), 1),
    ]);
    let expected_minus5_month =
        BTreeMap::from([("2026-03".to_string(), 2), ("2026-04".to_string(), 1)]);

    // 1. SQLite fallback path (`db.filter_messages`) before Tantivy sync.
    let sql_utc = db.filter_messages(&MessageSearchQuery {
        room: Some("room_a".into()),
        limit: 10,
        ..Default::default()
    })?;
    assert_eq!(sql_utc.total, 3);
    assert_eq!(sql_utc.facets.day, expected_utc_day);
    assert_eq!(sql_utc.facets.month, expected_utc_month);

    let sql_plus8 = db.filter_messages(&MessageSearchQuery {
        room: Some("room_a".into()),
        limit: 10,
        tz_offset_mins: 480,
        ..Default::default()
    })?;
    assert_eq!(sql_plus8.total, 3);
    assert_eq!(sql_plus8.facets.day, expected_plus8_day);
    assert_eq!(sql_plus8.facets.month, expected_plus8_month);

    let sql_minus5 = db.filter_messages(&MessageSearchQuery {
        room: Some("room_a".into()),
        limit: 10,
        tz_offset_mins: -300,
        ..Default::default()
    })?;
    assert_eq!(sql_minus5.total, 3);
    assert_eq!(sql_minus5.facets.day, expected_minus5_day);
    assert_eq!(sql_minus5.facets.month, expected_minus5_month);

    // Disjunctive date filter on SQLite fallback (narrowed to 1 hit and to 0 hits).
    let sql_disj = db.filter_messages(&MessageSearchQuery {
        room: Some("room_a".into()),
        after: Some(ts_apr02_10utc - 3600),
        before: Some(ts_apr02_10utc + 3600),
        limit: 10,
        tz_offset_mins: 480,
        ..Default::default()
    })?;
    assert_eq!(sql_disj.total, 1);
    assert_eq!(sql_disj.facets.day, expected_plus8_day);
    assert_eq!(sql_disj.facets.month, expected_plus8_month);

    let sql_zero_hits = db.filter_messages(&MessageSearchQuery {
        room: Some("room_a".into()),
        after: Some(1_776_000_000),
        before: Some(1_776_086_400),
        limit: 10,
        tz_offset_mins: -300,
        ..Default::default()
    })?;
    assert_eq!(sql_zero_hits.total, 0);
    assert_eq!(sql_zero_hits.facets.day, expected_minus5_day);
    assert_eq!(sql_zero_hits.facets.month, expected_minus5_month);

    let sql_skip = db.filter_messages(&MessageSearchQuery {
        room: Some("room_a".into()),
        skip_facets: true,
        tz_offset_mins: 480,
        ..Default::default()
    })?;
    assert!(sql_skip.facets.day.is_empty());

    // 2. Tantivy search path (exact parity with SQLite fallback).
    sync_dirty(&db)?;
    let reader = SearchReader::open(db.paths(), &db.meta().archive_uid)?;

    let tv_utc = reader.search_messages(
        &db,
        &MessageSearchQuery {
            text: "季度预算".into(),
            room: Some("room_a".into()),
            limit: 10,
            ..Default::default()
        },
    )?;
    assert_eq!(tv_utc.total, 3);
    assert_eq!(tv_utc.facets.day, expected_utc_day);
    assert_eq!(tv_utc.facets.month, expected_utc_month);

    let tv_plus8 = reader.search_messages(
        &db,
        &MessageSearchQuery {
            text: "季度预算".into(),
            room: Some("room_a".into()),
            limit: 10,
            tz_offset_mins: 480,
            ..Default::default()
        },
    )?;
    assert_eq!(tv_plus8.total, 3);
    assert_eq!(tv_plus8.facets.day, expected_plus8_day);
    assert_eq!(tv_plus8.facets.month, expected_plus8_month);

    let tv_minus5 = reader.search_messages(
        &db,
        &MessageSearchQuery {
            text: "季度预算".into(),
            room: Some("room_a".into()),
            limit: 10,
            tz_offset_mins: -300,
            ..Default::default()
        },
    )?;
    assert_eq!(tv_minus5.total, 3);
    assert_eq!(tv_minus5.facets.day, expected_minus5_day);
    assert_eq!(tv_minus5.facets.month, expected_minus5_month);

    // Disjunctive date filter on Tantivy (1-hit window and 0-hit window).
    let tv_disj = reader.search_messages(
        &db,
        &MessageSearchQuery {
            text: "季度预算".into(),
            room: Some("room_a".into()),
            after: Some(ts_apr02_10utc - 3600),
            before: Some(ts_apr02_10utc + 3600),
            limit: 10,
            tz_offset_mins: 480,
            ..Default::default()
        },
    )?;
    assert_eq!(tv_disj.total, 1);
    assert_eq!(tv_disj.facets.day, expected_plus8_day);
    assert_eq!(tv_disj.facets.month, expected_plus8_month);

    let tv_zero = reader.search_messages(
        &db,
        &MessageSearchQuery {
            text: "季度预算".into(),
            room: Some("room_a".into()),
            after: Some(1_776_000_000),
            before: Some(1_776_086_400),
            limit: 10,
            tz_offset_mins: -300,
            ..Default::default()
        },
    )?;
    assert_eq!(tv_zero.total, 0);
    assert_eq!(tv_zero.facets.day, expected_minus5_day);
    assert_eq!(tv_zero.facets.month, expected_minus5_month);

    // Tagged search (text + tag) with disjunctive date facets even on a 0-hit window.
    let tagged_zero = reader.search_messages(
        &db,
        &MessageSearchQuery {
            text: "季度预算".into(),
            tag: Some("finance".into()),
            after: Some(1_776_000_000),
            before: Some(1_776_086_400),
            limit: 10,
            tz_offset_mins: 480,
            ..Default::default()
        },
    )?;
    assert_eq!(tagged_zero.total, 0);
    assert_eq!(tagged_zero.facets.day, expected_plus8_day);
    assert_eq!(tagged_zero.facets.month, expected_plus8_month);

    // Empty-text tagged search routes to SQLite fallback and preserves timezone day facets.
    let tagged_empty_text = reader.search_messages(
        &db,
        &MessageSearchQuery {
            tag: Some("finance".into()),
            limit: 10,
            tz_offset_mins: 480,
            ..Default::default()
        },
    )?;
    assert_eq!(tagged_empty_text.total, 3);
    assert_eq!(tagged_empty_text.facets.day, expected_plus8_day);
    assert_eq!(tagged_empty_text.facets.month, expected_plus8_month);

    let tv_skip = reader.search_messages(
        &db,
        &MessageSearchQuery {
            text: "季度预算".into(),
            room: Some("room_a".into()),
            skip_facets: true,
            tz_offset_mins: 480,
            ..Default::default()
        },
    )?;
    assert!(tv_skip.facets.day.is_empty());

    Ok(())
}

#[test]
fn rebuild_and_sync_dirty_report_progress_and_busy_error() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "rebuild-progress")?;
    let records: Vec<_> = (1..=5).map(|i| message(i, "progress probe")).collect();
    db.ingest_batch(&records)?;

    let mut sync_events = Vec::new();
    let flushed = sync_dirty_with_progress(&db, |done, total| {
        sync_events.push((done, total));
    })?;
    assert_eq!(flushed, 5);
    assert_eq!(sync_events.first().copied(), Some((0, 5)));
    assert_eq!(sync_events.last().copied(), Some((5, 5)));
    for &(done, total) in &sync_events {
        assert!(done <= total);
    }

    let session = rebuild_begin(&db)?;
    let busy_err = match rebuild_begin(&db) {
        Ok(_) => bail!("expected concurrent rebuild_begin to fail with RebuildBusyError"),
        Err(err) => err,
    };
    assert!(
        busy_err.downcast_ref::<RebuildBusyError>().is_some(),
        "expected RebuildBusyError, got {busy_err:#}"
    );

    let mut stage_events = Vec::new();
    let staged = session.stage_with_progress(|done, total| {
        stage_events.push((done, total));
    })?;
    assert_eq!(stage_events.first().copied(), Some((0, 5)));
    assert_eq!(stage_events.last().copied(), Some((5, 5)));
    for &(done, total) in &stage_events {
        assert!(done <= total);
    }
    let report = rebuild_finalize_commit(&db, staged)?;
    assert_eq!(report.messages_indexed, 5);

    let mut offline_events = Vec::new();
    let offline_report = rebuild_with_progress(&db, |done, total| {
        offline_events.push((done, total));
    })?;
    assert_eq!(offline_report.messages_indexed, 5);
    assert_eq!(offline_events.first().copied(), Some((0, 5)));
    assert_eq!(offline_events.last().copied(), Some((5, 5)));

    Ok(())
}

