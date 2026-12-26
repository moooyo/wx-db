use super::*;
use rusqlite::Connection;
use wx_protocol::MessageInput;

#[test]
fn resolves_real_sender_and_outgoing_from_name2id() -> Result<()> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (10, 'wxid_me', 0);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (394, 'friend_a', 1);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (500, 'member_b', 0);
         CREATE TABLE Msg_dm(
           local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
           local_type INTEGER, create_time INTEGER, message_content TEXT,
           packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
           real_sender_id INTEGER
         );
         INSERT INTO Msg_dm VALUES (1, 10, 1001, 1, 1700000001, 'self status 3', NULL, 3, 0, 10);
         INSERT INTO Msg_dm VALUES (2, 11, 1002, 1, 1700000002, 'friend status 3', NULL, 3, 0, 394);
         INSERT INTO Msg_dm VALUES (3, 12, 1003, 1, 1700000003, 'self status 2', NULL, 2, 0, 10);
         CREATE TABLE Msg_grp(
           local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
           local_type INTEGER, create_time INTEGER, message_content TEXT,
           packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
           real_sender_id INTEGER
         );
         INSERT INTO Msg_grp VALUES (1, 20, 2001, 1, 1700000010, 'member_b:\nhello group', NULL, 3, 0, 500);
         INSERT INTO Msg_grp VALUES (2, 21, 2002, 1, 1700000011, 'note:\nmy own msg', NULL, 3, 0, 10);",
    )?;

    let mut md5_to_room = HashMap::new();
    let id_to_name = populate_name2id(&conn, &mut md5_to_room);
    let raw_key = [0u8; 32];
    let mut kc = DerivedKeyCache::default();
    let mut empty_voices = LazyVoiceStore::from_map(HashMap::new(), &raw_key, &mut kc);
    let mut empty_media = LazyMediaIndex::empty(Path::new(""), &raw_key);
    let empty_emos = HashMap::new();
    let mut pending = Vec::new();
    let mut out = ExtractOutput {
        records: Vec::new(),
        staged_blobs: HashMap::new(),
        shards_scanned: 0,
        shards_skipped: 0,
    };

    extract_msg_table(
        &conn,
        "message_0.db",
        "Msg_dm",
        "friend_a",
        "wxid_me",
        &id_to_name,
        false,
        "b1",
        &TableCursor::default(),
        Some(0),
        1_800_000_000,
        1_800_000_000_000,
        &mut empty_voices,
        &mut empty_media,
        &empty_emos,
        None,
        &mut pending,
        &mut out,
    )?;
    extract_msg_table(
        &conn,
        "message_0.db",
        "Msg_grp",
        "123@chatroom",
        "wxid_me",
        &id_to_name,
        false,
        "b1",
        &TableCursor::default(),
        Some(0),
        1_800_000_000,
        1_800_000_000_000,
        &mut empty_voices,
        &mut empty_media,
        &empty_emos,
        None,
        &mut pending,
        &mut out,
    )?;

    let msgs: Vec<&MessageInput> = out
        .records
        .iter()
        .filter_map(|r| match r {
            IngestRecord::Message(m) => Some(m),
            _ => None,
        })
        .collect();
    assert_eq!(msgs.len(), 5);
    // DM: self status=3 -> sender=wxid_me, outgoing=true
    assert_eq!(msgs[0].sender, "wxid_me");
    assert!(msgs[0].outgoing);
    // DM: friend status=3 -> sender=friend_a, outgoing=false
    assert_eq!(msgs[1].sender, "friend_a");
    assert!(!msgs[1].outgoing);
    // DM: self status=2 -> sender=wxid_me, outgoing=true
    assert_eq!(msgs[2].sender, "wxid_me");
    assert!(msgs[2].outgoing);
    // Group: member_b prefix stripped, outgoing=false
    assert_eq!(msgs[3].sender, "member_b");
    assert!(!msgs[3].outgoing);
    assert_eq!(msgs[3].text, "hello group");
    // Group: self message preserves user's own `note:\n` text, outgoing=true
    assert_eq!(msgs[4].sender, "wxid_me");
    assert!(msgs[4].outgoing);
    assert_eq!(msgs[4].text, "note:\nmy own msg");
    Ok(())
}

#[test]
fn macos_forwarded_record_media_stages_rec_images_and_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let rec_dir = tmp
        .path()
        .join("msg/attach/aabbccdd00112233445566778899aabb/2026-12/Rec/42");
    fs::create_dir_all(&rec_dir)?;

    // Valid minimal PNG bytes (decode_dat passes through raw PNG directly)
    let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 125, 79, 255]));
    let mut png_bytes = Vec::new();
    img.write_to(
        &mut std::io::Cursor::new(&mut png_bytes),
        image::ImageFormat::Png,
    )?;
    let img2 = image::RgbaImage::from_pixel(2, 2, image::Rgba([180, 68, 43, 255]));
    let mut png2_bytes = Vec::new();
    img2.write_to(
        &mut std::io::Cursor::new(&mut png2_bytes),
        image::ImageFormat::Png,
    )?;

    fs::write(rec_dir.join("rec_img_1.dat"), &png_bytes)?;
    fs::write(rec_dir.join("rec_img_1_t.dat"), &png_bytes)?;
    fs::write(
        rec_dir.join("0123456789abcdef0123456789abcdef.dat"),
        &png2_bytes,
    )?;
    fs::write(rec_dir.join("会议纪要.pdf"), b"%PDF-1.4\n% demo\n")?;

    let mut by_md5 = HashMap::new();
    let mut files_by_name = HashMap::new();
    let mut msg_thumbs = HashMap::new();
    index_msg_media_dirs(tmp.path(), &mut by_md5, &mut files_by_name, &mut msg_thumbs);

    let xml = r#"<msg><appmsg><title>群聊的聊天记录</title><recorditem><![CDATA[
        <recordinfo><datalist>
            <dataitem datatype="2" dataid="rec_img_1">
                <sourcename>林知夏</sourcename>
            </dataitem>
            <dataitem datatype="8" dataid="rec_file_1">
                <sourcename>王可</sourcename>
                <datatitle>会议纪要.pdf</datatitle>
            </dataitem>
            <dataitem datatype="17" dataid="rec_nested_1">
                <sourcename>陈一舟</sourcename>
                <recordxml><recordinfo><datalist>
                    <dataitem datatype="2" dataid="rec_inner_img">
                        <sourcename>周屿</sourcename>
                        <fullmd5>0123456789abcdef0123456789abcdef</fullmd5>
                    </dataitem>
                </datalist></recordinfo></recordxml>
            </dataitem>
        </datalist></recordinfo>
    ]]></recorditem></appmsg></msg>"#;

    let mut staged = HashMap::new();
    let mut atts = Vec::new();
    stage_macos_forwarded_media(
        xml,
        &by_md5,
        &files_by_name,
        None,
        None,
        &mut staged,
        &mut atts,
    );

    assert_eq!(atts.len(), 3);
    assert_eq!(atts[0].slot, "fwd_0");
    assert_eq!(atts[0].role, "image");
    assert_eq!(atts[0].filename.as_deref(), Some("rec_img_1"));
    assert!(atts[0].blob_sha256.is_some());
    assert!(atts[0].thumb_sha256.is_some());

    assert_eq!(atts[1].slot, "fwd_1");
    assert_eq!(atts[1].role, "file");
    assert_eq!(atts[1].filename.as_deref(), Some("rec_file_1"));
    assert_eq!(atts[1].mime.as_deref(), Some("application/pdf"));

    assert_eq!(atts[2].slot, "fwd_2");
    assert_eq!(atts[2].role, "image");
    assert_eq!(atts[2].filename.as_deref(), Some("rec_inner_img"));
    assert!(staged.len() >= 3);
    Ok(())
}

#[test]
fn extract_distinguishes_in_place_and_independent_recalls() -> Result<()> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_me', 0);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (2, 'friend_a', 1);
         CREATE TABLE Msg_dm(
           local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
           local_type INTEGER, create_time INTEGER, message_content TEXT,
           packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
           real_sender_id INTEGER
         );
         INSERT INTO Msg_dm VALUES (
           1, 10, 5001, 10002, 1700000001,
           '<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>5001</newmsgid><replacemsg><![CDATA[\"张三\" 撤回了一条消息]]></replacemsg></revokemsg></sysmsg>',
           NULL, 3, 0, 2
         );
         INSERT INTO Msg_dm VALUES (
           2, 11, 5002, 10002, 1700000002,
           '<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>5000</newmsgid><replacemsg><![CDATA[\"张三\" 撤回了一条消息]]></replacemsg></revokemsg></sysmsg>',
           NULL, 3, 0, 2
         );",
    )?;

    let mut md5_to_room = HashMap::new();
    let id_to_name = populate_name2id(&conn, &mut md5_to_room);
    let raw_key = [0u8; 32];
    let mut kc = DerivedKeyCache::default();
    let mut empty_voices = LazyVoiceStore::from_map(HashMap::new(), &raw_key, &mut kc);
    let mut empty_media = LazyMediaIndex::empty(Path::new(""), &raw_key);
    let empty_emos = HashMap::new();
    let mut pending = Vec::new();
    let mut out = ExtractOutput {
        records: Vec::new(),
        staged_blobs: HashMap::new(),
        shards_scanned: 0,
        shards_skipped: 0,
    };

    extract_msg_table(
        &conn,
        "message_0.db",
        "Msg_dm",
        "friend_a",
        "wxid_me",
        &id_to_name,
        false,
        "b1",
        &TableCursor::default(),
        Some(0),
        1_800_000_000,
        1_800_000_000_000,
        &mut empty_voices,
        &mut empty_media,
        &empty_emos,
        None,
        &mut pending,
        &mut out,
    )?;

    let msgs: Vec<&MessageInput> = out
        .records
        .iter()
        .filter_map(|r| match r {
            IngestRecord::Message(m) => Some(m),
            _ => None,
        })
        .collect();
    assert_eq!(msgs.len(), 2);
    // Row 1: in-place recall (newmsgid == server_id) -> recalled = true
    assert!(msgs[0].recalled);
    assert_eq!(msgs[0].recall_target_server_id, Some(5001));
    // Row 2: independent recall notice (newmsgid != server_id) -> notice itself not recalled
    assert!(!msgs[1].recalled);
    assert_eq!(msgs[1].recall_target_server_id, Some(5000));
    Ok(())
}

#[test]
fn upsert_pending_upgrade_deduplicates_and_keeps_earliest_expiry() {
    let mut pending = Vec::new();
    let mk = |q: &str, exp: i64, msg_key: &str| PendingUpgrade {
        msg_key: msg_key.into(),
        source_key: "b1:message_0.db:room1:7".into(),
        room_id: "room1".into(),
        slot: "main".into(),
        role: "image".into(),
        media_md5: "aabbcc".into(),
        current_quality: q.into(),
        expires_ms: exp,
        server_id: None,
        filename: None,
        create_time: None,
        candidate_paths: Vec::new(),
    };
    upsert_pending_upgrade(&mut pending, mk("none", 1_000_000, "loc:b1:message_0.db:room1:7"));
    upsert_pending_upgrade(&mut pending, mk("none", 2_000_000, "srv:room1:99"));
    upsert_pending_upgrade(&mut pending, mk("thumb", 3_000_000, "srv:room1:99"));
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].msg_key, "srv:room1:99");
    assert_eq!(pending[0].current_quality, "thumb");
    assert_eq!(
        pending[0].expires_ms, 1_000_000,
        "expiry must not extend on repeated rescans"
    );
}

#[test]
fn incremental_cursor_captures_out_of_order_history_and_holds_on_deferred_rows() -> Result<()> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE Msg_dm(
           local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
           local_type INTEGER, create_time INTEGER, message_content TEXT,
           packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
           real_sender_id INTEGER
         );
         INSERT INTO Msg_dm VALUES (1, 1000, 1001, 1, 1700000001, 'initial', NULL, 3, 0, NULL);
         -- Out-of-order backfilled history row: older sort_seq & create_time, higher local_id!
         INSERT INTO Msg_dm VALUES (2, 500, 1002, 1, 1690000000, 'migrated history', NULL, 3, 0, NULL);",
    )?;
    let raw_key = [0u8; 32];
    let mut kc = DerivedKeyCache::default();
    let mut voices = LazyVoiceStore::from_map(HashMap::new(), &raw_key, &mut kc);
    let id_to_name = HashMap::new();
    let mut empty_media = LazyMediaIndex::empty(Path::new(""), &raw_key);
    let empty_emos = HashMap::new();
    let mut pending = Vec::new();
    let mut out = ExtractOutput {
        records: Vec::new(),
        staged_blobs: HashMap::new(),
        shards_scanned: 0,
        shards_skipped: 0,
    };

    let cur0 = TableCursor {
        last_sort_seq: 1000,
        last_local_id: 1,
        max_local_id: 1,
    };
    let (cur1, deferred1) = extract_msg_table(
        &conn,
        "message_0.db",
        "Msg_dm",
        "friend_a",
        "wxid_me",
        &id_to_name,
        false,
        "b1",
        &cur0,
        None,
        1_800_000_000,
        1_800_000_000_000,
        &mut voices,
        &mut empty_media,
        &empty_emos,
        None,
        &mut pending,
        &mut out,
    )?;
    assert!(!deferred1);
    assert_eq!(cur1.max_local_id, 2);
    assert_eq!(out.records.len(), 1, "must capture out-of-order local_id=2");

    // Now insert a brand-new server_id=0 row (<60s old) + a subsequent server_id>0 row:
    // cursor must NOT advance past the deferred row and had_deferred must be true.
    conn.execute(
        "INSERT INTO Msg_dm VALUES (3, 1001, 0, 1, 1799999990, 'pending send', NULL, 2, 0, NULL)",
        [],
    )?;
    conn.execute(
        "INSERT INTO Msg_dm VALUES (4, 1002, 1004, 1, 1799999995, 'after pending', NULL, 3, 0, NULL)",
        [],
    )?;
    out.records.clear();
    let (cur2, deferred2) = extract_msg_table(
        &conn,
        "message_0.db",
        "Msg_dm",
        "friend_a",
        "wxid_me",
        &id_to_name,
        false,
        "b1",
        &cur1,
        None,
        1_800_000_000,
        1_800_000_000_000,
        &mut voices,
        &mut empty_media,
        &empty_emos,
        None,
        &mut pending,
        &mut out,
    )?;
    assert!(deferred2);
    assert_eq!(cur2, cur1, "cursor must not advance past deferred server_id=0 row");
    Ok(())
}

#[test]
fn mp4_completeness_rejects_truncated_download_and_accepts_valid_boxes() {
    // Complete minimal MP4: 16B ftyp + 16B moov + 12B mdat = 44B
    let mut valid = Vec::new();
    valid.extend_from_slice(&16u32.to_be_bytes());
    valid.extend_from_slice(b"ftypisom\0\0\0\0");
    valid.extend_from_slice(&16u32.to_be_bytes());
    valid.extend_from_slice(b"moov\0\0\0\0\0\0\0\0");
    valid.extend_from_slice(&12u32.to_be_bytes());
    valid.extend_from_slice(b"mdat1234");
    assert!(is_complete_mp4(&valid));

    // Truncated MP4: mdat claims 5000 bytes but only 4 bytes are on disk
    let mut truncated = valid[..32].to_vec();
    truncated.extend_from_slice(&5000u32.to_be_bytes());
    truncated.extend_from_slice(b"mdat1234");
    assert!(!is_complete_mp4(&truncated));

    // Missing moov/moof (typical progressive download before tail moov arrives)
    let mut no_moov = Vec::new();
    no_moov.extend_from_slice(&16u32.to_be_bytes());
    no_moov.extend_from_slice(b"ftypisom\0\0\0\0");
    no_moov.extend_from_slice(&12u32.to_be_bytes());
    no_moov.extend_from_slice(b"mdat1234");
    assert!(!is_complete_mp4(&no_moov));
}

#[test]
fn extract_sessions_ignores_sort_timestamp_and_emits_only_hidden_or_draft() -> Result<()> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE SessionTable (
            username TEXT,
            sort_timestamp INTEGER,
            last_timestamp INTEGER,
            is_hidden INTEGER,
            draft TEXT
        );
        INSERT INTO SessionTable VALUES ('wxid_sort_gt_last', 1797435222, 1797434727, 0, '');
        INSERT INTO SessionTable VALUES ('wxid_draft', 1797435000, 1797435000, 0, 'unsent');
        INSERT INTO SessionTable VALUES ('wxid_hidden', 1797434000, 1797434000, 1, NULL);",
    )?;
    let mut md5_to_room = HashMap::new();
    let mut records = Vec::new();
    extract_sessions(&conn, &mut md5_to_room, &mut records)?;

    assert_eq!(
        md5_to_room.get(&md5_hex("wxid_sort_gt_last")).map(String::as_str),
        Some("wxid_sort_gt_last")
    );
    assert_eq!(records.len(), 2);
    let rooms: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            IngestRecord::SessionMeta(sm) => Some(sm.room_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(rooms, vec!["wxid_draft", "wxid_hidden"]);
    Ok(())
}

#[test]
fn text_only_incremental_tick_skips_media_dir_and_hardlink_scan() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let wx_dir = tmp.path().join("wx");
    let msg_dir = wx_dir.join("db_storage/message");
    let hl_dir = wx_dir.join("db_storage/hardlink");
    fs::create_dir_all(&msg_dir)?;
    fs::create_dir_all(&hl_dir)?;
    fs::create_dir_all(wx_dir.join("msg/attach/unrelated/2020-01/Img"))?;

    // Deliberately write invalid bytes to `hardlink.db`: any eager decrypt would return Err.
    let hl_db = hl_dir.join("hardlink.db");
    fs::write(&hl_db, b"not-a-sqlite-db-must-not-be-opened")?;

    let room = "wxid_peer_lazy";
    let room_md5 = md5_hex(room);
    let tbl = format!("Msg_{room_md5}");
    let msg_db = msg_dir.join("message_0.db");
    let conn = Connection::open(&msg_db)?;
    conn.execute_batch(&format!(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = WAL;
         CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_me', 0);
         INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (2, '{room}', 1);
         CREATE TABLE \"{tbl}\"(
           local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
           local_type INTEGER, create_time INTEGER, message_content TEXT,
           packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
           real_sender_id INTEGER
         );"
    ))?;

    let now_secs = now_ms() / 1000;
    let ym = unix_ts_to_yyyy_mm(now_secs);
    let raw_key = [0u8; 32];
    let mut kc = DerivedKeyCache::default();
    let mut state = CollectorState::default();

    // Tick 1: plain text message -> zero media dir scans, zero hardlink.db opens, zero xor_tail scans.
    conn.execute(
        &format!("INSERT INTO \"{tbl}\" VALUES (1, 10, 7001, 1, ?1, 'just plain text', NULL, 3, 0, 2)"),
        [now_secs - 120],
    )?;
    let (out1, stats1) =
        extract_incremental_inner(&wx_dir, "wxid_me", &raw_key, &mut state, None, &mut kc)?;
    assert_eq!(out1.records.len(), 1);
    assert_eq!(
        stats1,
        MediaScanStats {
            dir_scans: 0,
            hardlink_loads: 0,
            xor_tail_scans: 0,
        },
        "text-only incremental tick must not scan media dirs or open hardlink.db"
    );

    // Tick 2: image message whose original exists at the targeted O(1) path -> still zero full dir scans or hardlink.db opens!
    let targeted_md5 = "11111111111111111111111111111111";
    let jpeg = [
        0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0, 1, 0xFF, 0xD9,
    ];
    let targeted_img_dir = wx_dir.join("msg/attach").join(&room_md5).join(&ym).join("Img");
    fs::create_dir_all(&targeted_img_dir)?;
    fs::write(targeted_img_dir.join(format!("{targeted_md5}.dat")), jpeg)?;
    let xml_targeted = format!(r#"<msg><img md5="{targeted_md5}" /></msg>"#);
    conn.execute(
        &format!("INSERT INTO \"{tbl}\" VALUES (2, 11, 7002, 3, ?1, ?2, NULL, 3, 0, 2)"),
        rusqlite::params![now_secs - 60, xml_targeted],
    )?;
    let (out2, stats2) =
        extract_incremental_inner(&wx_dir, "wxid_me", &raw_key, &mut state, None, &mut kc)?;
    assert_eq!(stats2.dir_scans, 0, "targeted O(1) image hit must skip full dir scan");
    assert_eq!(stats2.hardlink_loads, 0, "targeted O(1) image hit must skip hardlink.db");
    let img_msg = out2
        .records
        .iter()
        .find_map(|r| match r {
            IngestRecord::Message(m) if m.server_id == Some(7002) => Some(m),
            _ => None,
        })
        .expect("image message 7002");
    assert_eq!(img_msg.attachments.len(), 1);
    assert_eq!(img_msg.attachments[0].quality, "original");

    // Tick 3: image message stored in a non-standard directory -> lazily loads hardlink.db & scans dirs once.
    fs::remove_file(&hl_db)?;
    let hl_conn = Connection::open(&hl_db)?;
    hl_conn.execute_batch("PRAGMA page_size = 4096; CREATE TABLE dir2id(username TEXT);")?;
    drop(hl_conn);
    let fallback_md5 = "22222222222222222222222222222222";
    let custom_dir = wx_dir.join("msg/attach/custom_bucket");
    fs::create_dir_all(&custom_dir)?;
    fs::write(custom_dir.join(format!("{fallback_md5}.dat")), jpeg)?;
    let xml_fallback = format!(r#"<msg><img md5="{fallback_md5}" /></msg>"#);
    conn.execute(
        &format!("INSERT INTO \"{tbl}\" VALUES (3, 12, 7003, 3, ?1, ?2, NULL, 3, 0, 2)"),
        rusqlite::params![now_secs - 30, xml_fallback],
    )?;
    let (out3, stats3) =
        extract_incremental_inner(&wx_dir, "wxid_me", &raw_key, &mut state, None, &mut kc)?;
    assert_eq!(stats3.hardlink_loads, 1);
    assert_eq!(stats3.dir_scans, 1);
    let fallback_msg = out3
        .records
        .iter()
        .find_map(|r| match r {
            IngestRecord::Message(m) if m.server_id == Some(7003) => Some(m),
            _ => None,
        })
        .expect("fallback image message 7003");
    assert_eq!(fallback_msg.attachments.len(), 1);
    assert_eq!(fallback_msg.attachments[0].quality, "original");
    Ok(())
}

#[test]
fn db_read_retry_recovers_transient_corrupt_and_preserves_db_label_on_failure() -> Result<()> {
    let make_corrupt = || -> anyhow::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::DatabaseCorrupt,
                extended_code: rusqlite::ffi::SQLITE_CORRUPT,
            },
            Some("database disk image is malformed".into()),
        )
        .into()
    };

    // 1. Transient SQLITE_CORRUPT + wrapped checkpoint change recover within retry budget.
    let mut attempts = 0usize;
    let val = with_db_read_retry("message_0.db", || {
        attempts += 1;
        match attempts {
            1 => Err(make_corrupt()),
            2 => Err(anyhow::anyhow!(
                "database file changed during snapshot open (concurrent checkpoint)"
            )
            .context("failed to open snapshot of message_0.db")),
            _ => Ok(42usize),
        }
    })?;
    assert_eq!(val, 42);
    assert_eq!(attempts, 3);

    // 2. Persistent SQLITE_CORRUPT exhausts retries and surfaces DB label + root message.
    let mut corrupt_attempts = 0usize;
    let err = with_db_read_retry("contact.db", || -> Result<()> {
        corrupt_attempts += 1;
        Err(make_corrupt())
    })
    .expect_err("persistent corrupt DB must fail");
    assert_eq!(corrupt_attempts, DB_READ_RETRY_BACKOFFS.len() + 1);
    let full = format!("{err:#}");
    assert!(full.contains("failed to read contact.db"), "got: {full}");
    assert!(
        full.contains("database disk image is malformed"),
        "got: {full}"
    );

    // 3. Non-transient error fails immediately without waiting through retries.
    let mut non_transient_attempts = 0usize;
    let err = with_db_read_retry("sns.db", || -> Result<()> {
        non_transient_attempts += 1;
        anyhow::bail!("WeChat schema changed")
    })
    .expect_err("non-transient error must fail");
    assert_eq!(non_transient_attempts, 1);
    assert!(format!("{err:#}").contains("failed to read sns.db"));
    Ok(())
}

