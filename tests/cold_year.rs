use std::{fs, path::Path, process::Command};

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use wx_db::db::{export_cold_year, ArchiveDb, ColdTimeline, MessageRow, TimelinePage};

fn archive_snapshot(dir: &Path) -> Result<()> {
    let db = ArchiveDb::init(dir, "owner")?;
    db.conn().execute_batch(
        "INSERT INTO messages (id, msg_key, source_key, room_id, sender, msg_type, sent_ts,
                               sort_seq, recalled, text, note, raw_json, updated_ms)
         VALUES (1, 'old', NULL, 'room', 'sender', 1, unixepoch('2023-12-31 23:59:59'), 1, 0, 'old', NULL, '', 1),
                (2, 'start', 'source-id', 'room', 'sender', 1, unixepoch('2024-01-01'), 2, 1, 'saved', 'note', '', 2),
                (3, 'end', NULL, 'room', 'sender', 1, unixepoch('2024-12-31 23:59:59'), 3, 0, 'end', NULL, '', 3),
                (4, 'new', NULL, 'room', 'sender', 1, unixepoch('2025-01-01'), 4, 0, 'new', NULL, '', 4);
         INSERT INTO message_raw VALUES (1, x'01'), (2, x'02');
         INSERT INTO blobs (sha256, bytes, ocr_text, first_seen_ms) VALUES
             ('original', 2, 'image text', 1), ('thumb', 1, NULL, 1), ('other', 3, NULL, 1);
         INSERT INTO message_attachments (message_id, slot, role, quality, blob_sha256, thumb_sha256)
         VALUES (1, 'main', 'image', 'original', 'other', NULL),
                (2, 'main', 'image', 'original', 'original', 'thumb'),
                (3, 'main', 'image', 'original', 'original', NULL);
         INSERT INTO entity_tags VALUES ('message', 2, 'keep'), ('message', 4, 'skip');
         INSERT INTO articles (canonical_key, publisher_id, canonical_url, capture_state, updated_ms)
         VALUES ('article', 'publisher', 'https://example.invalid/a', 'pending', 1);
         INSERT INTO article_refs (article_id, message_id, item_index, room_id)
         VALUES (1, 2, 0, 'room'), (1, 4, 0, 'room');",
    )?;
    db.snapshot(&dir.join("source%?#.db"), None)?;
    Ok(())
}

#[test]
fn exports_one_year_with_references_through_the_cli() -> Result<()> {
    let dir = tempfile::tempdir()?;
    archive_snapshot(dir.path())?;
    let snapshot = dir.path().join("source%?#.db");
    let candidate = dir.path().join("year-2024.db");
    let result = Command::new(env!("CARGO_BIN_EXE_wx-db"))
        .args(["export-cold-year", "--year", "2024", "--snapshot"])
        .arg(&snapshot)
        .arg("--output")
        .arg(&candidate)
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&result.stdout)?;
    for (field, count) in [
        ("messages", 2),
        ("raw_messages", 1),
        ("attachments", 2),
        ("blobs", 2),
        ("tags", 1),
        ("article_refs", 1),
    ] {
        assert_eq!(report[field], count, "{field}");
    }
    let db = Connection::open_with_flags(&candidate, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let key: String = db.query_row(
        "SELECT group_concat(msg_key ORDER BY id) FROM messages",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(key, "start,end");
    let owned: (i64, String, String, Vec<u8>) = db.query_row(
        "SELECT m.recalled, m.note, m.source_key, r.raw_zstd FROM messages m
         JOIN message_raw r ON r.message_id = m.id WHERE m.id = 2",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    assert_eq!(owned, (1, "note".into(), "source-id".into(), vec![2]));
    let linked: (String, String, String) = db.query_row(
        "SELECT a.canonical_key, t.tag, b.ocr_text FROM article_refs a
         JOIN message_tags t USING (message_id) JOIN message_attachments ma USING (message_id)
         JOIN blobs b ON b.sha256 = ma.blob_sha256",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(
        linked,
        ("article".into(), "keep".into(), "image text".into())
    );
    let mut check = db.prepare("PRAGMA foreign_key_check")?;
    assert!(check.query([])?.next()?.is_none());
    assert!(fs::metadata(&candidate)?.permissions().readonly());
    assert!(!candidate.with_extension("db-wal").exists());
    assert!(export_cold_year(&snapshot, 2024, &candidate).is_err());
    let archive = ArchiveDb::open_readonly(dir.path())?;
    let count: i64 = archive
        .conn()
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))?;
    assert_eq!(count, 4);
    Ok(())
}

#[test]
fn cold_timeline_paginates_across_years_and_prefers_hot_rows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    archive_snapshot(dir.path())?;
    let root = dir.path();
    let snapshot = root.join("source%?#.db");
    let older = root.join("year-2023.db");
    let newer = root.join("year-2024.db");
    export_cold_year(&snapshot, 2023, &older)?;
    export_cold_year(&snapshot, 2024, &newer)?;
    let db = ArchiveDb::open(root)?;
    // Exercise both overlap and cold-only reads without moving anything in a live archive.
    db.conn().execute_batch(
        "DELETE FROM messages WHERE id IN (1, 3);
         UPDATE messages SET text = 'edited', sender = 'updated' WHERE id = 2;",
    )?;
    drop(db);
    let mut timeline = ColdTimeline::open(root, &[newer.clone(), older])?;
    let ids = |rows: &[MessageRow]| rows.iter().map(|row| row.id).collect::<Vec<_>>();
    let key = |row: &MessageRow| (row.sent_ts, row.sort_seq, row.id);
    let latest = timeline.room_messages("room", None, TimelinePage::Latest, 2)?;
    assert_eq!(ids(&latest), [3, 4]);
    assert_eq!(
        latest[0].attachments[0].ocr_text.as_deref(),
        Some("image text")
    );
    let previous =
        timeline.room_messages("room", None, TimelinePage::Before(key(&latest[0])), 2)?;
    assert_eq!(ids(&previous), [1, 2]);
    assert_eq!(previous[1].text, "edited");
    assert_eq!(previous[1].tags_json.as_deref(), Some("[\"keep\"]"));
    assert_eq!(
        ids(&timeline.room_messages("room", None, TimelinePage::After(key(&previous[1])), 2)?),
        [3, 4]
    );
    let filtered = timeline.room_messages(
        "room",
        Some("sender"),
        TimelinePage::Before(key(&latest[0])),
        1,
    )?;
    assert_eq!(ids(&filtered), [1]);
    assert!(ColdTimeline::open(root, &[newer.clone(), newer.clone()]).is_err());
    let foreign = tempfile::tempdir()?;
    ArchiveDb::init(foreign.path(), "another archive")?;
    assert!(ColdTimeline::open(foreign.path(), std::slice::from_ref(&newer)).is_err());

    let (ts, seq, id) = key(&latest[1]);
    let result = Command::new(env!("CARGO_BIN_EXE_wx-db"))
        .arg("--root")
        .arg(root)
        .args(["cold-timeline", "room", "--limit", "1", "--before"])
        .arg(format!("{ts}:{seq}:{id}"))
        .arg("--cold")
        .arg(newer)
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&result.stdout)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], 3);
    Ok(())
}

#[test]
fn missing_thumbnail_blob_does_not_publish_a_candidate() -> Result<()> {
    let dir = tempfile::tempdir()?;
    archive_snapshot(dir.path())?;
    let snapshot = dir.path().join("source%?#.db");
    let conn = Connection::open(&snapshot)?;
    conn.execute_batch("PRAGMA foreign_keys = OFF; DELETE FROM blobs WHERE sha256 = 'thumb';")?;
    drop(conn);

    let output = dir.path().join("year-2024.db");
    let err = export_cold_year(&snapshot, 2024, &output).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(code, _))
            if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
    ));
    assert!(!output.exists());
    Ok(())
}

#[test]
fn invalid_snapshot_does_not_publish_a_candidate() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let snapshot = dir.path().join("invalid.db");
    Connection::open(&snapshot)?.execute_batch("PRAGMA user_version = 1;")?;
    let output = dir.path().join("year-2024.db");
    let err = export_cold_year(&snapshot, 2024, &output).unwrap_err();
    assert!(err.to_string().contains("expected archive snapshot schema"));
    assert!(!output.exists());
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}
