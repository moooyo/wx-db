use super::*;
use crate::wechat::normalize::unix_ts_to_yyyy_mm;
use rusqlite::Connection;
use wx_store::{db::ArchiveDb, objects};

#[test]
fn realtime_collector_captures_text_recall_voice_and_image_upgrade() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let wx_dir = tmp.path().join("wx");
    let msg_dir = wx_dir.join("db_storage/message");
    let contact_dir = wx_dir.join("db_storage/contact");
    fs::create_dir_all(&msg_dir)?;
    fs::create_dir_all(&contact_dir)?;

    let room = "wxid_friend_rt";
    let room_md5 = md5_hex(room);
    let msg_tbl = format!("Msg_{room_md5}");

    let contact_conn = Connection::open(contact_dir.join("contact.db"))?;
    contact_conn.execute_batch(
        "PRAGMA page_size = 4096; PRAGMA journal_mode = WAL;
         CREATE TABLE contact(username TEXT PRIMARY KEY, nick_name TEXT);
         INSERT INTO contact VALUES ('wxid_friend_rt', '小王');",
    )?;

    let msg_conn = Connection::open(msg_dir.join("message_0.db"))?;
    msg_conn.execute_batch(&format!(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_me', 0);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (2, '{room}', 1);
         CREATE TABLE \"{msg_tbl}\"(
           local_id INTEGER PRIMARY KEY,
           sort_seq INTEGER,
           server_id INTEGER,
           local_type INTEGER,
           create_time INTEGER,
           message_content TEXT,
           packed_info_data BLOB,
           status INTEGER,
           WCDB_CT_message_content INTEGER,
           real_sender_id INTEGER
         );
         INSERT INTO \"{msg_tbl}\" VALUES (1, 10, 1000, 1, 1700000000, 'old baseline', NULL, 3, 0, 2);"
    ))?;

    let media_conn = Connection::open(msg_dir.join("media_0.db"))?;
    media_conn.execute_batch(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE VoiceInfo(chat_name_id INTEGER, svr_id INTEGER, voice_data BLOB);",
    )?;

    let mut rt = RealtimeCollector::open(
        RealtimeOptions {
            wechat_dir: wx_dir.clone(),
            wxid: "wxid_me".into(),
            source_batch: Some("rt1".into()),
            replay_since_ts: None,
        },
        [0u8; 32],
    )?;
    assert_eq!(rt.message_shard_count(), 1);
    assert_eq!(rt.media_shard_count(), 1);
    assert!(rt.poll_once()?.is_empty(), "baseline should emit nothing");

    // 1. Insert text message AND recall it in-place BEFORE the next poll!
    let ts = 1_765_000_000i64; // 2025-12
    msg_conn.execute(
        &format!("INSERT INTO \"{msg_tbl}\" VALUES (2, 20, 2001, 1, ?1, '秒撤的秘密消息', NULL, 3, 0, 2)"),
        [ts],
    )?;
    msg_conn.execute(
        &format!(
            "UPDATE \"{msg_tbl}\" SET local_type = 10002, message_content = '<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>2001</newmsgid><replacemsg><![CDATA[\"小王\" 撤回了一条消息]]></replacemsg></revokemsg></sysmsg>' WHERE local_id = 2"
        ),
        [],
    )?;

    // 2. Insert a voice message (SILK arrives slightly later in media_0.db-wal) + an image message
    //    (thumbnail first, HD original later).
    let img_md5 = "0123456789abcdef0123456789abcdef";
    msg_conn.execute(
        &format!("INSERT INTO \"{msg_tbl}\" VALUES (3, 30, 2002, 34, ?1, '<msg><voicemsg/></msg>', NULL, 3, 0, 2)"),
        [ts + 1],
    )?;
    msg_conn.execute(
        &format!(
            "INSERT INTO \"{msg_tbl}\" VALUES (4, 40, 2003, 3, ?1, '<msg><img md5=\"{img_md5}\"/></msg>', NULL, 3, 0, 2)"
        ),
        [ts + 2],
    )?;

    let evs1 = rt.poll_once()?;
    // Expect: (1) original text for 2001, (2) in-place recall for 2001, (3) voice msg 2002, (4) image msg 2003
    assert_eq!(evs1.len(), 4);
    assert_eq!(evs1[0].kind, RealtimeEventKind::Message);
    assert_eq!(evs1[1].kind, RealtimeEventKind::Recall);
    assert_eq!(rt.pending_voice_count(), 1);
    assert_eq!(rt.pending_media_count(), 1);

    // Verify ingesting evs1 into ArchiveDb preserves original pre-recall text!
    let archive_tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(archive_tmp.path(), "personal")?;
    for ev in &evs1 {
        for b in &ev.blobs {
            let _ = objects::put_bytes(db.paths(), &b.data)?;
        }
        db.ingest_batch(std::slice::from_ref(&ev.record))?;
    }
    let (saved_text, saved_recalled): (String, i64) = db.conn().query_row(
        "SELECT text, recalled FROM messages WHERE msg_key = 'srv:wxid_friend_rt:2001'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(saved_text, "秒撤的秘密消息");
    assert_eq!(saved_recalled, 1);

    // 3. Voice SILK lands in media_0.db-wal AND image _t.dat thumbnail lands on disk.
    let silk_bytes = b"\x02#!SILK_V3_realtime_audio_payload".to_vec();
    media_conn.execute("INSERT INTO VoiceInfo VALUES (2, 2002, ?1)", [&silk_bytes])?;

    let ym = unix_ts_to_yyyy_mm(ts + 2);
    let img_dir = wx_dir
        .join("msg/attach")
        .join(&room_md5)
        .join(&ym)
        .join("Img");
    fs::create_dir_all(&img_dir)?;
    let mut thumb_png = Vec::new();
    image::RgbaImage::from_pixel(2, 2, image::Rgba([20, 40, 60, 255])).write_to(
        &mut std::io::Cursor::new(&mut thumb_png),
        image::ImageFormat::Png,
    )?;
    // Plain XOR-encoded .dat thumbnail (key = 0x5A)
    let xor_thumb: Vec<u8> = thumb_png.iter().map(|b| b ^ 0x5A).collect();
    fs::write(img_dir.join(format!("{img_md5}_t.dat")), &xor_thumb)?;

    let evs2 = rt.poll_once()?;
    assert_eq!(
        evs2.len(),
        2,
        "must emit voice upgrade + image thumb upgrade"
    );
    assert!(evs2
        .iter()
        .all(|e| e.kind == RealtimeEventKind::MediaUpgrade));
    assert_eq!(rt.pending_voice_count(), 0);
    assert_eq!(rt.pending_media_count(), 1, "still waiting for HD original");

    // 4. HD original _h.dat lands on disk -> upgrades thumb -> original and clears pending queue!
    let mut hd_png = Vec::new();
    image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 100, 50, 255])).write_to(
        &mut std::io::Cursor::new(&mut hd_png),
        image::ImageFormat::Png,
    )?;
    let xor_hd: Vec<u8> = hd_png.iter().map(|b| b ^ 0x5A).collect();
    fs::write(img_dir.join(format!("{img_md5}_h.dat")), &xor_hd)?;

    let evs3 = rt.poll_once()?;
    assert_eq!(evs3.len(), 1);
    assert_eq!(evs3[0].kind, RealtimeEventKind::MediaUpgrade);
    assert_eq!(evs3[0].blobs.len(), 2, "original + thumb blobs");
    assert_eq!(rt.pending_media_count(), 0);

    for ev in evs2.iter().chain(evs3.iter()) {
        for b in &ev.blobs {
            let _ = objects::put_bytes(db.paths(), &b.data)?;
        }
        db.ingest_batch(std::slice::from_ref(&ev.record))?;
    }
    let voice_q: String = db.conn().query_row(
        "SELECT a.quality FROM message_attachments a JOIN messages m ON m.id = a.message_id WHERE m.msg_key = 'srv:wxid_friend_rt:2002'",
        [],
        |r| r.get(0),
    )?;
    let img_q: String = db.conn().query_row(
        "SELECT a.quality FROM message_attachments a JOIN messages m ON m.id = a.message_id WHERE m.msg_key = 'srv:wxid_friend_rt:2003'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(voice_q, "original");
    assert_eq!(img_q, "original");
    Ok(())
}

#[test]
fn realtime_collector_captures_hardlink_wal_image_and_delayed_chat_file() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let wx_dir = tmp.path().join("wx");
    let msg_dir = wx_dir.join("db_storage/message");
    let hl_dir = wx_dir.join("db_storage/hardlink");
    fs::create_dir_all(&msg_dir)?;
    fs::create_dir_all(&hl_dir)?;

    let room = "wxid_hl_peer";
    let room_md5 = md5_hex(room);
    let msg_tbl = format!("Msg_{room_md5}");

    let msg_conn = Connection::open(msg_dir.join("message_0.db"))?;
    msg_conn.execute_batch(&format!(
        "PRAGMA page_size = 4096; PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, '{room}', 1);
         CREATE TABLE \"{msg_tbl}\"(
           local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
           local_type INTEGER, create_time INTEGER, message_content TEXT,
           packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
           real_sender_id INTEGER
         );"
    ))?;

    let hl_conn = Connection::open(hl_dir.join("hardlink.db"))?;
    hl_conn.execute_batch(
        "PRAGMA page_size = 4096; PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE dir2id(username TEXT);
         INSERT INTO dir2id(rowid, username) VALUES (1, 'legacy_room_dir');
         INSERT INTO dir2id(rowid, username) VALUES (2, '2024-01');
         CREATE TABLE image_hardlink_info_v4(md5 TEXT, file_name TEXT, dir1 INTEGER, dir2 INTEGER);",
    )?;

    let mut rt = RealtimeCollector::open(
        RealtimeOptions {
            wechat_dir: wx_dir.clone(),
            wxid: "wxid_me".into(),
            source_batch: Some("rt2".into()),
            replay_since_ts: None,
        },
        [0u8; 32],
    )?;

    // Image lives in an older deduplicated hardlink directory (not current YYYY-MM)!
    let dedup_md5 = "fedcba9876543210fedcba9876543210";
    let legacy_img_dir = wx_dir.join("msg/attach/legacy_room_dir/2024-01/Img");
    fs::create_dir_all(&legacy_img_dir)?;
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(2, 2, image::Rgba([9, 88, 177, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
    fs::write(legacy_img_dir.join(format!("{dedup_md5}.dat")), &png)?;
    hl_conn.execute(
        "INSERT INTO image_hardlink_info_v4 VALUES (?1, ?2, 1, 2)",
        rusqlite::params![dedup_md5, format!("{dedup_md5}.dat")],
    )?;

    let ts = 1_765_000_100i64;
    let file_local_type: i64 = (6i64 << 32) | 49i64;
    msg_conn.execute(
        &format!("INSERT INTO \"{msg_tbl}\" VALUES (1, 10, 3001, 3, ?1, '<msg><img md5=\"{dedup_md5}\"/></msg>', NULL, 3, 0, 1)"),
        [ts],
    )?;
    msg_conn.execute(
        &format!("INSERT INTO \"{msg_tbl}\" VALUES (2, 20, 3002, ?1, ?2, '<msg><appmsg><title>合同.pdf</title></appmsg></msg>', NULL, 3, 0, 1)"),
        rusqlite::params![file_local_type, ts + 1],
    )?;

    let evs1 = rt.poll_once()?;
    assert_eq!(evs1.len(), 2);
    // Deduplicated hardlink image resolved immediately on first poll via hardlink.db-wal!
    assert_eq!(evs1[0].blobs.len(), 1);
    // Chat file not yet downloaded -> queued as pending.
    assert_eq!(evs1[1].blobs.len(), 0);
    assert_eq!(rt.pending_media_count(), 1);

    // Chat file lands on disk -> requires 2 stable ticks to avoid reading partial download.
    let ym = unix_ts_to_yyyy_mm(ts + 1);
    let file_dir = wx_dir.join("msg/file").join(&ym);
    fs::create_dir_all(&file_dir)?;
    fs::write(file_dir.join("合同.pdf"), b"%PDF-1.7\nrealtime contract\n")?;

    assert!(
        rt.poll_once()?.is_empty(),
        "first observation records size/mtime"
    );
    let evs2 = rt.poll_once()?;
    assert_eq!(evs2.len(), 1);
    assert_eq!(evs2[0].kind, RealtimeEventKind::MediaUpgrade);
    assert_eq!(evs2[0].blobs.len(), 1);
    assert_eq!(evs2[0].blobs[0].data, b"%PDF-1.7\nrealtime contract\n");
    assert_eq!(rt.pending_media_count(), 0);
    Ok(())
}

#[test]
fn realtime_collector_syncs_group_name_changes_via_contact_wal_and_sysmsg() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let wx_dir = tmp.path().join("wx");
    let msg_dir = wx_dir.join("db_storage/message");
    let contact_dir = wx_dir.join("db_storage/contact");
    fs::create_dir_all(&msg_dir)?;
    fs::create_dir_all(&contact_dir)?;

    let room = "999888777@chatroom";
    let room_md5 = md5_hex(room);
    let msg_tbl = format!("Msg_{room_md5}");

    let contact_conn = Connection::open(contact_dir.join("contact.db"))?;
    contact_conn.execute_batch(&format!(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE contact(username TEXT PRIMARY KEY, alias TEXT, remark TEXT, nick_name TEXT);
         INSERT INTO contact VALUES ('wxid_other', '', '', 'Unchanged Friend');
         INSERT INTO contact VALUES ('{room}', '', '', '');"
    ))?;

    let msg_conn = Connection::open(msg_dir.join("message_0.db"))?;
    msg_conn.execute_batch(&format!(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_me', 0);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (2, '{room}', 1);
         CREATE TABLE \"{msg_tbl}\"(
           local_id INTEGER PRIMARY KEY,
           sort_seq INTEGER,
           server_id INTEGER,
           local_type INTEGER,
           create_time INTEGER,
           message_content TEXT,
           packed_info_data BLOB,
           status INTEGER,
           WCDB_CT_message_content INTEGER,
           real_sender_id INTEGER
         );
         INSERT INTO \"{msg_tbl}\" VALUES (1, 10, 1000, 1, 1700000000, 'baseline', NULL, 3, 0, 2);"
    ))?;

    let mut rt = RealtimeCollector::open(
        RealtimeOptions {
            wechat_dir: wx_dir.clone(),
            wxid: "wxid_me".into(),
            source_batch: Some("rt_rename".into()),
            replay_since_ts: None,
        },
        [0u8; 32],
    )?;
    assert!(rt.poll_once()?.is_empty(), "baseline should emit nothing");

    // 1. Live rename sysmsg arrives in message_0.db-wal BEFORE contact.db updates!
    let rename_xml = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA["$username$"修改群名为“$remark$”]]></template><link_list><link name="username" type="link_profile"><memberlist><member><username><![CDATA[wxid_alice]]></username><nickname><![CDATA[Alice]]></nickname></member></memberlist></link><link name="remark" type="link_plain"><plain><![CDATA[已结算]]></plain></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
    msg_conn.execute(
        &format!("INSERT INTO \"{msg_tbl}\" VALUES (2, 20, 2001, 10002, 1765000100, ?1, NULL, 3, 0, 2)"),
        [rename_xml],
    )?;

    let evs1 = rt.poll_once()?;
    assert_eq!(evs1.len(), 2, "expected message + ContactUpdate");
    assert_eq!(evs1[0].kind, RealtimeEventKind::Message);
    match &evs1[0].record {
        IngestRecord::Message(m) => {
            assert_eq!(m.text, "\"Alice\"修改群名为“已结算”");
        }
        other => panic!("expected Message, got {other:?}"),
    }
    assert_eq!(evs1[1].kind, RealtimeEventKind::ContactUpdate);
    match &evs1[1].record {
        IngestRecord::Contact(c) => {
            assert_eq!(c.handle, room);
            assert_eq!(c.kind, "group");
            assert_eq!(c.nickname.as_deref(), Some("已结算"));
        }
        other => panic!("expected Contact, got {other:?}"),
    }

    // 2. When contact.db-wal commits the SAME name, no duplicate ContactUpdate is emitted
    //    (and unchanged neighbor 'wxid_other' on the same leaf page is NOT emitted).
    contact_conn.execute(
        "UPDATE contact SET nick_name = '已结算' WHERE username = ?1",
        [room],
    )?;
    assert!(
        rt.poll_once()?.is_empty(),
        "matching contact.db commit should not emit duplicate"
    );

    // 3. Subsequent rename in contact.db-wal (e.g., another rename or user remark edit)
    //    emits exactly ONE ContactUpdate and updates ArchiveDb room title!
    contact_conn.execute(
        "UPDATE contact SET nick_name = '已归档' WHERE username = ?1",
        [room],
    )?;
    let evs2 = rt.poll_once()?;
    assert_eq!(evs2.len(), 1);
    assert_eq!(evs2[0].kind, RealtimeEventKind::ContactUpdate);

    let archive_tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(archive_tmp.path(), "personal")?;
    for ev in evs1.iter().chain(evs2.iter()) {
        db.ingest_batch(std::slice::from_ref(&ev.record))?;
    }
    let rooms = db.list_rooms(10)?;
    let r = rooms.iter().find(|r| r.room_id == room).expect("room exists");
    assert_eq!(r.title, "已归档");
    Ok(())
}

#[test]
fn realtime_collector_preserves_cursors_and_recovers_after_transient_page_read_error(
) -> Result<()> {
    use crate::wechat::crypto::{create_reserved_sqlite_db, encrypt_page, PAGE_SIZE};

    let tmp = tempfile::tempdir()?;
    let wx_dir = tmp.path().join("wx");
    let msg_dir = wx_dir.join("db_storage/message");
    fs::create_dir_all(&msg_dir)?;

    let room = "wxid_friend_tear";
    let room_md5 = md5_hex(room);
    let msg_tbl = format!("Msg_{room_md5}");

    let plain_base = tmp.path().join("plain_base.db");
    {
        let c = create_reserved_sqlite_db(&plain_base)?;
        c.execute_batch(&format!(
            "CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_me', 0);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (2, '{room}', 1);
             CREATE TABLE \"{msg_tbl}\"(
               local_id INTEGER PRIMARY KEY,
               sort_seq INTEGER,
               server_id INTEGER,
               local_type INTEGER,
               create_time INTEGER,
               message_content TEXT,
               packed_info_data BLOB,
               status INTEGER,
               WCDB_CT_message_content INTEGER,
               real_sender_id INTEGER
             );
             INSERT INTO \"{msg_tbl}\" VALUES (1, 10, 1001, 1, 1700000001, 'seed', NULL, 3, 0, 2);"
        ))?;
    }

    let big_body = "M".repeat(5_000);
    let plain_after = tmp.path().join("plain_after.db");
    fs::copy(&plain_base, &plain_after)?;
    {
        let c = Connection::open(&plain_after)?;
        c.execute(
            &format!(
                "INSERT INTO \"{msg_tbl}\" VALUES (2, 20, 1002, 1, 1700000002, ?1, NULL, 3, 0, 2)"
            ),
            rusqlite::params![big_body],
        )?;
        c.execute(
            &format!(
                "INSERT INTO \"{msg_tbl}\" VALUES (3, 30, 1003, 1, 1700000003, 'after-overflow', NULL, 3, 0, 2)"
            ),
            [],
        )?;
    }

    let raw_key = [0x55u8; 32];
    let salt = [0x99u8; 16];
    let iv = [0x77u8; 16];
    let mut kc = DerivedKeyCache::default();
    let (enc_key, mac_key) = kc.get_or_derive(&raw_key, &salt);

    let encrypt_all = |plain: &[u8]| -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(plain.len());
        for (pno, page) in plain.as_chunks::<PAGE_SIZE>().0.iter().enumerate() {
            out.extend_from_slice(&encrypt_page(
                &enc_key, &mac_key, &salt, &iv, pno as u32, page,
            )?);
        }
        Ok(out)
    };

    let enc_base = encrypt_all(&fs::read(&plain_base)?)?;
    let enc_after = encrypt_all(&fs::read(&plain_after)?)?;
    assert!(
        enc_after.len() > enc_base.len(),
        "overflow row must allocate additional pages"
    );

    let db_path = msg_dir.join("message_0.db");
    fs::write(&db_path, &enc_base)?;

    let mut rt = RealtimeCollector::open(
        RealtimeOptions {
            wechat_dir: wx_dir.clone(),
            wxid: "wxid_me".into(),
            source_batch: Some("rt_tear".into()),
            replay_since_ts: None,
        },
        raw_key,
    )?;
    assert_eq!(
        rt.msg_shards["message_0.db"].tables[&msg_tbl].high_water_local_id,
        1
    );

    // Simulate a concurrent checkpoint landing with a transiently torn encrypted overflow page
    // for row 2 while the leaf page containing rows 1, 2, 3 is otherwise intact.
    let total_pages = enc_after.len() / PAGE_SIZE;
    let mut torn_after = enc_after.clone();
    torn_after[(total_pages - 1) * PAGE_SIZE + 64] ^= 0xFF;
    fs::write(&db_path, &torn_after)?;

    let err = rt.poll_once();
    assert!(
        err.is_err(),
        "poll_once must propagate transient overflow page-read error instead of advancing cursors"
    );
    assert_eq!(
        rt.msg_shards["message_0.db"].tables[&msg_tbl].high_water_local_id,
        1,
        "high_water_local_id must not advance on page-read failure"
    );
    assert!(
        rt.snapshot_confirmed_cursors().is_empty(),
        "confirmed_cursor must not advance on page-read failure"
    );

    // Heal the torn page and retry: both the overflow message (row 2) and row 3 must recover.
    fs::write(&db_path, &enc_after)?;
    let recovered = rt.poll_once()?;
    assert_eq!(recovered.len(), 2);
    let texts: Vec<&str> = recovered
        .iter()
        .filter_map(|e| match &e.record {
            IngestRecord::Message(m) => Some(m.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec![big_body.as_str(), "after-overflow"]);
    assert_eq!(
        rt.msg_shards["message_0.db"].tables[&msg_tbl].high_water_local_id,
        3
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn hardlinked_historical_media_with_old_mtime_and_fresh_ctime_is_observed() -> Result<()> {
    use std::time::{Duration, SystemTime};

    let tmp = tempfile::tempdir()?;
    let wechat_dir = tmp.path().join("wx");
    let room_a = wechat_dir.join("msg/attach/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/2026-12/Img");
    let room_b = wechat_dir.join("msg/attach/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/2026-12/Img");
    fs::create_dir_all(wechat_dir.join("db_storage"))?;
    fs::create_dir_all(&room_a)?;
    fs::create_dir_all(&room_b)?;

    let src = room_a.join("11111111111111111111111111111111.dat");
    let dst = room_b.join("22222222222222222222222222222222.dat");
    fs::write(&src, b"\xFF\xD8\xFF\xE0demo-jpeg-payload\xFF\xD9")?;

    // Backdate mtime by 2 hours before creating the cross-room hardlink so `dst` has an old mtime
    // (outside the 5-minute window) alongside a fresh ctime.
    let two_hours_ago = SystemTime::now() - Duration::from_secs(2 * 3600);
    fs::OpenOptions::new()
        .write(true)
        .open(&src)?
        .set_modified(two_hours_ago)?;
    fs::hard_link(&src, &dst)?;

    let mut collector = RealtimeCollector::open(
        RealtimeOptions {
            wechat_dir: wechat_dir.clone(),
            wxid: "wxid_me".into(),
            source_batch: Some("hl_ctime".into()),
            replay_since_ts: None,
        },
        [0u8; 32],
    )?;

    let now = wx_protocol::now_ms();
    collector.observe_historical_media_path(dst.clone(), now, true);
    assert_eq!(
        collector.historical_candidate_count(),
        1,
        "fresh ctime on cross-room hardlink must pass require_recent_mtime"
    );

    // A genuinely stale file whose both mtime and ctime are older than 5 minutes is still skipped.
    let future_now = now + 60 * 60 * 1000;
    let mut collector2 = RealtimeCollector::open(
        RealtimeOptions {
            wechat_dir,
            wxid: "wxid_me".into(),
            source_batch: Some("hl_stale".into()),
            replay_since_ts: None,
        },
        [0u8; 32],
    )?;
    collector2.observe_historical_media_path(dst, future_now, true);
    assert_eq!(collector2.historical_candidate_count(), 0);
    Ok(())
}
