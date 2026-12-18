use std::io::Cursor;

use rusqlite::OpenFlags;

use super::manifest::WECHAT_IOS_DOMAIN;
use super::*;
use crate::wechat::normalize::md5_hex;

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn encode_bytes_field(tag: u32, data: &[u8], out: &mut Vec<u8>) {
    encode_varint(((tag as u64) << 3) | 2, out);
    encode_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

fn add_backup_file(manifest: &Connection, backup_dir: &Path, rel_path: &str, bytes: &[u8]) {
    let fid = hex::encode(Sha256::digest(rel_path.as_bytes()))[..40].to_string();
    let shard = backup_dir.join(&fid[..2]);
    fs::create_dir_all(&shard).unwrap();
    fs::write(shard.join(&fid), bytes).unwrap();
    manifest
        .execute(
            "INSERT INTO Files(fileID, domain, relativePath, flags) VALUES(?1, ?2, ?3, 1)",
            rusqlite::params![fid, WECHAT_IOS_DOMAIN, rel_path],
        )
        .unwrap();
}

#[test]
fn ios_doctor_and_standalone_import_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let backup_dir = tmp.path().join("backup");
    fs::create_dir_all(&backup_dir).unwrap();

    let self_wxid = "wxid_self_owner";
    let peer_wxid = "wxid_alice";
    let room_wxid = "10001@chatroom";
    let acct_md5 = md5_hex(self_wxid);
    let peer_md5 = md5_hex(peer_wxid);
    let room_md5 = md5_hex(room_wxid);

    // Build synthetic WCDB_Contact.sqlite with tags and OpenIMContact
    let contact_src = tmp.path().join("WCDB_Contact.sqlite");
    {
        let c = Connection::open(&contact_src).unwrap();
        c.execute(
            "CREATE TABLE Friend (userName TEXT, dbContactRemark BLOB, dbContactChatRoom BLOB, dbContactProfile BLOB)",
            [],
        )
        .unwrap();
        c.execute(
            "CREATE TABLE ContactTagTable (uiID INTEGER, nsName TEXT)",
            [],
        )
        .unwrap();
        c.execute(
            "CREATE TABLE ContactTagRelationTable (uiID INTEGER, userName TEXT)",
            [],
        )
        .unwrap();
        c.execute("INSERT INTO ContactTagTable VALUES (1, 'Friends')", [])
            .unwrap();
        c.execute(
            "INSERT INTO ContactTagRelationTable VALUES (1, ?1)",
            [peer_wxid],
        )
        .unwrap();

        let mut alice_remark = Vec::new();
        encode_bytes_field(1, b"Alice", &mut alice_remark);
        encode_bytes_field(2, b"alice_id", &mut alice_remark);
        encode_bytes_field(3, b"Alice Remark", &mut alice_remark);
        let mut alice_prof = Vec::new();
        encode_bytes_field(2, b"CN", &mut alice_prof);
        encode_bytes_field(3, b"Shanghai", &mut alice_prof);
        encode_bytes_field(5, b"Hello world", &mut alice_prof);
        c.execute(
            "INSERT INTO Friend VALUES (?1, ?2, NULL, ?3)",
            rusqlite::params![peer_wxid, alice_remark, alice_prof],
        )
        .unwrap();

        let mut room_remark = Vec::new();
        encode_bytes_field(1, b"Dev Group", &mut room_remark);
        let mut room_blob = Vec::new();
        encode_bytes_field(
            1,
            format!("{self_wxid};{peer_wxid}").as_bytes(),
            &mut room_blob,
        );
        encode_bytes_field(2, self_wxid.as_bytes(), &mut room_blob);
        encode_bytes_field(
            6,
            format!(
                "<RoomData><Member UserName=\"{peer_wxid}\"><DisplayName>Ali</DisplayName></Member></RoomData>"
            )
            .as_bytes(),
            &mut room_blob,
        );
        c.execute(
            "INSERT INTO Friend VALUES (?1, ?2, ?3, NULL)",
            rusqlite::params![room_wxid, room_remark, room_blob],
        )
        .unwrap();
    }

    // Build synthetic message_1.sqlite including plain Zstd row
    let msg_src = tmp.path().join("message_1.sqlite");
    {
        let c = Connection::open(&msg_src).unwrap();
        c.execute(
            &format!(
                "CREATE TABLE \"Chat_{peer_md5}\" (CreateTime INTEGER, Des INTEGER, MesLocalID INTEGER, Message BLOB, MesSvrID INTEGER, Type INTEGER, WCDB_CT_Message INTEGER)"
            ),
            [],
        )
        .unwrap();
        let zstd_hello = zstd::stream::encode_all(Cursor::new(b"hi from zstd ios"), 1).unwrap();
        c.execute(
            &format!(
                "INSERT INTO \"Chat_{peer_md5}\" VALUES (1700000100, 1, 1, ?1, 90001, 1, 2)"
            ),
            [zstd_hello],
        )
        .unwrap();
        c.execute(
            &format!("INSERT INTO \"Chat_{peer_md5}\" VALUES (1700000200, 0, 2, '<msg><img/></msg>', 90002, 3, 0)"),
            [],
        )
        .unwrap();
        c.execute(
            &format!("INSERT INTO \"Chat_{peer_md5}\" VALUES (1700000300, 1, 3, '<msg><voicemsg/></msg>', 90003, 34, 0)"),
            [],
        )
        .unwrap();
        c.execute(
            &format!("INSERT INTO \"Chat_{peer_md5}\" VALUES (1700000400, 0, 4, '<msg><videomsg/></msg>', 90004, 43, 0)"),
            [],
        )
        .unwrap();
        c.execute(
            &format!(
                "CREATE TABLE \"Chat_{room_md5}\" (CreateTime INTEGER, Des INTEGER, MesLocalID INTEGER, Message TEXT, MesSvrID INTEGER, Type INTEGER, WCDB_CT_Message INTEGER)"
            ),
            [],
        )
        .unwrap();
        let quote_xml = format!(
            "{peer_wxid}:\n<msg><appmsg><title>reply text</title><type>57</type><refermsg><svrid>90001</svrid></refermsg></appmsg></msg>"
        );
        c.execute(
            &format!(
                "INSERT INTO \"Chat_{room_md5}\" VALUES (1700000500, 1, 10, ?1, 90010, 49, 0)"
            ),
            [quote_xml],
        )
        .unwrap();
        c.execute(
            "CREATE TABLE \"Hello_test\" (CreateTime INTEGER, Des INTEGER, MesLocalID INTEGER, MesSvrID INTEGER, Type INTEGER, OpCode INTEGER, Status INTEGER, UsrName TEXT, Message TEXT)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO \"Hello_test\" VALUES (1700000600, 1, 1, 90011, 37, 2, 4, 'v3_abc@stranger', '<msg  hadmmcontactdelete=1 fromusername=\"wxid_newfriend\" fromnickname=\"Bob\" content=\"Hi &quot;team&quot;\" scene=\"14\" opcode=\"2\"/>')",
            [],
        )
        .unwrap();
    }

    // Build synthetic DB/MM.sqlite with MessageNewBizExtTable_0 + MessageBizExtTable
    let mm_src = tmp.path().join("MM.sqlite");
    {
        let c = Connection::open(&mm_src).unwrap();
        c.execute(
            "CREATE TABLE MessageNewBizExtTable_0 (bizId TEXT, chatUsername TEXT, msgLocalId INTEGER, msgType INTEGER, msgInnerType INTEGER, status INTEGER)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO MessageNewBizExtTable_0 VALUES ('10000500019999', ?1, 1, 49, 2000, 1)",
            [peer_wxid],
        )
        .unwrap();
        c.execute(
            "CREATE TABLE MessageBizExtTable (bizId TEXT, chatUsername TEXT, msgLocalId INTEGER, msgType INTEGER, msgInnerType INTEGER)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO MessageBizExtTable VALUES ('10000399018888', ?1, 10, 49, 2001)",
            [room_wxid],
        )
        .unwrap();
    }

    // Build synthetic brandTimelineMsg/message.db
    let bt_src = tmp.path().join("brand_timeline.db");
    {
        let c = Connection::open(&bt_src).unwrap();
        c.execute(
            "CREATE TABLE BrandTimeline (userName TEXT, createTime INTEGER, msgLocalId INTEGER, msgServerId INTEGER, type INTEGER, status INTEGER, message TEXT)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO BrandTimeline VALUES ('gh_demo_pub', 1700000700, 1, 90020, 49, 1, '<msg><appmsg><title>Demo Timeline Post</title><type>5</type><url>https://mp.weixin.qq.com/s?__biz=MzA=&amp;mid=100&amp;idx=1&amp;sn=abc</url></appmsg></msg>')",
            [],
        )
        .unwrap();
        c.execute(
            "CREATE TABLE BrandTimelineNotification (userName TEXT, createTime INTEGER, msgLocalId INTEGER, msgServerId INTEGER, type INTEGER, message TEXT)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO BrandTimelineNotification VALUES ('gh_demo_pub', 1700000710, 2, 90021, 1, 'Welcome subscriber')",
            [],
        )
        .unwrap();
    }

    let manifest = Connection::open(backup_dir.join("Manifest.db")).unwrap();
    manifest
        .execute(
            "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, flags INTEGER)",
            [],
        )
        .unwrap();
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/DB/WCDB_Contact.sqlite"),
        &fs::read(&contact_src).unwrap(),
    );
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/DB/message_1.sqlite"),
        &fs::read(&msg_src).unwrap(),
    );
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/DB/MM.sqlite"),
        &fs::read(&mm_src).unwrap(),
    );
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/brandTimelineMsg/message.db"),
        &fs::read(&bt_src).unwrap(),
    );
    let fake_jpg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0xFF, 0xD9];
    // Put HD image and Live Photo companion video in ImgV2/ to verify ImgV2 + Live Photo support.
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/ImgV2/{peer_md5}/2.pic_hd"),
        &fake_jpg,
    );
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/ImgV2/{peer_md5}/2.pic_hd.mp4"),
        b"\x00\x00\x00\x18ftypmp42fakelive",
    );
    // Ensure OpenData .pic_thum is NOT indexed as a chat file.
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/OpenData/{peer_md5}/2.pic_thum"),
        &fake_jpg,
    );
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/Audio/{peer_md5}/3.aud"),
        b"#!SILK_V3fakevoice",
    );
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/Video/{peer_md5}/4.mp4"),
        b"\x00\x00\x00\x18ftypmp42fakevideo",
    );
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/Video/{peer_md5}/4.video_thum"),
        &fake_jpg,
    );

    let doc = ios_doctor(&backup_dir, self_wxid, None).unwrap();
    assert!(doc.contact_db_found);
    assert!(doc.brand_timeline_db_found);
    assert_eq!(doc.message_dbs, vec!["DB/MM.sqlite", "DB/message_1.sqlite"]);
    assert_eq!(doc.chat_tables_found, 2);
    assert_eq!(doc.image_entries, 1);
    assert_eq!(doc.live_video_entries, 1);
    assert_eq!(doc.file_entries, 0);
    assert!(doc.errors.is_empty());

    let archive_root = tmp.path().join("archive");
    let mut db = ArchiveDb::init(&archive_root, "personal").unwrap();
    let state_path = tmp.path().join("ios-state.json");
    let rep = ios_collect_standalone(
        &backup_dir,
        self_wxid,
        &state_path,
        &mut db,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(rep.tables_scanned, 2);
    assert_eq!(rep.messages_extracted, 5);
    assert_eq!(rep.brand_timeline_extracted, 2);
    assert_eq!(rep.transfers_extracted, 2);
    assert_eq!(rep.friend_requests_extracted, 1);
    assert_eq!(rep.live_videos_extracted, 1);
    assert_eq!(rep.zstd_decompressed, 1);
    assert_eq!(rep.zstd_failed, 0);
    assert_eq!(rep.blobs_staged, 4);

    // Verify Live Photo attachment sorts strictly after `main` image attachment.
    let imgs: Vec<(String, String)> = db
        .conn()
        .prepare(
            "SELECT ma.slot, ma.role
             FROM message_attachments ma
             JOIN messages m ON m.id = ma.message_id
             WHERE m.msg_key = ?1
             ORDER BY ma.slot",
        )
        .unwrap()
        .query_map([format!("srv:{peer_wxid}:90002")], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        imgs,
        vec![
            ("main".to_string(), "image".to_string()),
            ("main_live_video".to_string(), "live_video".to_string())
        ]
    );

    // Verify transfer status mapping (iOS status=1 -> status_code=3) & red_envelope hb: prefix.
    let transfers = db.list_transfers(10).unwrap();
    assert_eq!(transfers.len(), 2);
    let tr = transfers
        .iter()
        .find(|t| t.transfer_id == "10000500019999")
        .unwrap();
    assert_eq!(tr.status_code, Some(3));
    assert_eq!(tr.server_id, Some(90001));
    assert!(transfers
        .iter()
        .any(|t| t.transfer_id == "hb:10000399018888" && t.kind == "red_envelope"));

    // Verify Hello_* friend request XML parsing (with unquoted sibling attr + &quot; entity).
    let frs = db.list_friend_requests(10).unwrap();
    assert_eq!(frs.len(), 1);
    assert_eq!(frs[0].username, "wxid_newfriend");
    assert_eq!(frs[0].content.as_deref(), Some("Hi \"team\""));
    assert_eq!(frs[0].remark.as_deref(), Some("Bob"));
    assert_eq!(frs[0].scene, Some(14));
    assert!(!frs[0].is_sender);

    let rep2 = ios_collect_standalone(
        &backup_dir,
        self_wxid,
        &state_path,
        &mut db,
        None,
        None,
        None,
        false,
    )
    .unwrap();
    assert_eq!(rep2.tables_scanned, 0);
    assert_eq!(rep2.tables_skipped, 2);
    assert_eq!(rep2.brand_timeline_extracted, 0);
    assert_eq!(rep2.transfers_extracted, 0);
    assert_eq!(rep2.friend_requests_extracted, 0);
    assert_eq!(rep2.live_videos_extracted, 0);
}

#[test]
fn ios_vfs_wal_overlay_and_im_chatroom_video_sender_fixup() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let backup_dir = tmp.path().join("backup");
    fs::create_dir_all(&backup_dir)?;

    let self_wxid = "wxid_self_owner";
    let im_room = "55555@im.chatroom";
    let acct_md5 = md5_hex(self_wxid);
    let im_md5 = md5_hex(im_room);

    let contact_src = tmp.path().join("WCDB_Contact.sqlite");
    {
        let c = Connection::open(&contact_src)?;
        c.execute(
            "CREATE TABLE Friend (userName TEXT, dbContactRemark BLOB, dbContactChatRoom BLOB, dbContactProfile BLOB)",
            [],
        )?;
        let mut rmk = Vec::new();
        encode_bytes_field(1, b"WeCom Group", &mut rmk);
        c.execute(
            "INSERT INTO Friend VALUES (?1, ?2, NULL, NULL)",
            rusqlite::params![im_room, rmk],
        )?;
    }

    // Create a WAL-mode message DB and keep a row strictly in -wal while copying both files into the backup.
    let msg_src = tmp.path().join("message_1.sqlite");
    let msg_wal_src = tmp.path().join("message_1.sqlite-wal");
    let (msg_bytes, wal_bytes) = {
        let c = Connection::open(&msg_src)?;
        c.execute_batch(&format!(
            "PRAGMA page_size = 16384;
             PRAGMA journal_mode = WAL;
             CREATE TABLE \"Chat_{im_md5}\" (
               CreateTime INTEGER, Des INTEGER, MesLocalID INTEGER,
               Message TEXT, MesSvrID INTEGER, Type INTEGER, WCDB_CT_Message INTEGER
             );
             INSERT INTO \"Chat_{im_md5}\" VALUES (
               1700000100, 1, 1,
               '<msg><videomsg fromusername=\"wxid_coworker\"/></msg>',
               80001, 43, 0
             );"
        ))?;
        let _ = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        let _reader = Connection::open_with_flags(&msg_src, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let _lock = _reader.prepare(&format!("SELECT count(*) FROM \"Chat_{im_md5}\""))?;
        c.execute(
            &format!(
                "INSERT INTO \"Chat_{im_md5}\" VALUES (1700000200, 1, 2, 'wxid_coworker:\nwal-only msg', 80002, 1, 0)"
            ),
            [],
        )?;
        (fs::read(&msg_src)?, fs::read(&msg_wal_src)?)
    };

    let manifest = Connection::open(backup_dir.join("Manifest.db"))?;
    manifest.execute(
        "CREATE TABLE Files (fileID TEXT PRIMARY KEY, domain TEXT, relativePath TEXT, flags INTEGER)",
        [],
    )?;
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/DB/WCDB_Contact.sqlite"),
        &fs::read(&contact_src)?,
    );
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/DB/message_1.sqlite"),
        &msg_bytes,
    );
    add_backup_file(
        &manifest,
        &backup_dir,
        &format!("Documents/{acct_md5}/DB/message_1.sqlite-wal"),
        &wal_bytes,
    );

    let archive_root = tmp.path().join("archive");
    let mut db = ArchiveDb::init(&archive_root, "personal")?;
    let state_path = tmp.path().join("ios-state.json");
    let rep = ios_collect_standalone(
        &backup_dir,
        self_wxid,
        &state_path,
        &mut db,
        None,
        None,
        None,
        false,
    )?;
    assert_eq!(rep.messages_extracted, 2);

    let video_sender: String = db.conn().query_row(
        "SELECT sender FROM messages WHERE msg_key = ?1",
        [format!("srv:{im_room}:80001")],
        |r| r.get(0),
    )?;
    assert_eq!(
        video_sender, "wxid_coworker",
        "@im.chatroom video message must extract true sender from fromusername"
    );
    let wal_text: String = db.conn().query_row(
        "SELECT text FROM messages WHERE msg_key = ?1",
        [format!("srv:{im_room}:80002")],
        |r| r.get(0),
    )?;
    assert_eq!(wal_text, "wal-only msg");
    Ok(())
}
