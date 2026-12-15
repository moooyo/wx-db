use std::fs;

use anyhow::Result;
use wx_db::{
    db::ArchiveDb,
    search::{self, MessageSearchQuery},
    wechat::{
        self,
        crypto::{create_reserved_sqlite_db, encrypt_page, DerivedKeyCache, PAGE_SIZE},
        extract::md5_hex,
    },
};

fn encrypt_sqlite_file(
    src: &std::path::Path,
    dst: &std::path::Path,
    raw_key: &[u8; 32],
) -> Result<()> {
    let salt = [0x33u8; 16];
    let iv = [0x44u8; 16];
    let mut cache = DerivedKeyCache::default();
    let (enc_key, mac_key) = cache.get_or_derive(raw_key, &salt);
    let plain = fs::read(src)?;
    let mut out = Vec::with_capacity(plain.len());
    for (pno, arr) in plain.as_chunks::<PAGE_SIZE>().0.iter().enumerate() {
        out.extend_from_slice(&encrypt_page(
            &enc_key, &mac_key, &salt, &iv, pno as u32, arr,
        )?);
    }
    fs::write(dst, out)?;
    Ok(())
}

fn encode_proto_packed_image_md5(md5: &str) -> Vec<u8> {
    // outer field 3 (wire 2): inner field 4 (wire 2): 32-byte ASCII md5
    let mut inner = vec![(4u8 << 3) | 2, md5.len() as u8];
    inner.extend_from_slice(md5.as_bytes());
    let mut outer = vec![(3u8 << 3) | 2, inner.len() as u8];
    outer.extend_from_slice(&inner);
    outer
}

#[test]
fn end_to_end_encrypted_wechat421_doctor_collect_upgrade_and_schema_guard() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let wx_dir = tmp.path().join("wechat_account");
    let db_storage = wx_dir.join("db_storage");
    fs::create_dir_all(db_storage.join("contact"))?;
    fs::create_dir_all(db_storage.join("head_image"))?;
    fs::create_dir_all(db_storage.join("emoticon"))?;
    fs::create_dir_all(db_storage.join("general"))?;
    fs::create_dir_all(db_storage.join("sns"))?;
    fs::create_dir_all(db_storage.join("message"))?;
    fs::create_dir_all(db_storage.join("hardlink"))?;
    let attach_dir = wx_dir.join("msg/attach/d1/d2");
    fs::create_dir_all(&attach_dir)?;

    let raw_key = [0x77u8; 32];
    let room = "chatroom_01@chatroom";
    let room_tbl = format!("Msg_{}", md5_hex(room));
    let biz_room = "gh_signal_desk";
    let biz_tbl = format!("Msg_{}", md5_hex(biz_room));
    let img_md5 = "0123456789abcdef0123456789abcdef";

    // 1. Build contact.db (encrypted, with group announcement).
    let plain_contact = tmp.path().join("p_contact.db");
    {
        let c = create_reserved_sqlite_db(&plain_contact)?;
        c.execute_batch(
            "PRAGMA page_size = 4096;
             CREATE TABLE contact(username TEXT, alias TEXT, remark TEXT, nick_name TEXT);
             CREATE TABLE chat_room_info_detail(username_ TEXT, announcement_ TEXT);
             INSERT INTO contact VALUES ('chatroom_01@chatroom', NULL, '研发大群', '研发群');
             INSERT INTO contact VALUES ('wxid_bob', 'bob_id', '老鲍', '鲍勃');
             INSERT INTO contact VALUES ('gh_signal_desk', NULL, NULL, 'Signal Desk');
             INSERT INTO chat_room_info_detail VALUES ('chatroom_01@chatroom', '每周三代码评审');",
        )?;
    }
    encrypt_sqlite_file(
        &plain_contact,
        &db_storage.join("contact/contact.db"),
        &raw_key,
    )?;

    // 1b. Build head_image.db with an avatar for wxid_bob.
    let plain_head = tmp.path().join("p_head.db");
    {
        let c = create_reserved_sqlite_db(&plain_head)?;
        c.execute_batch(
            "PRAGMA page_size = 4096;
             CREATE TABLE head_image(username TEXT, image_buffer BLOB);",
        )?;
        c.execute(
            "INSERT INTO head_image VALUES ('wxid_bob', ?1)",
            [b"\xFF\xD8\xFF\xE0\x00\x10JFIFavatar-bytes-123456\xFF\xD9".as_slice()],
        )?;
    }
    encrypt_sqlite_file(
        &plain_head,
        &db_storage.join("head_image/head_image.db"),
        &raw_key,
    )?;

    // 1c. Build general.db with a transfer record.
    let plain_gen = tmp.path().join("p_gen.db");
    {
        let c = create_reserved_sqlite_db(&plain_gen)?;
        c.execute_batch(
            "PRAGMA page_size = 4096;
             CREATE TABLE transferTable(transfer_id TEXT, session_name TEXT, pay_payer TEXT, pay_receiver TEXT, message_server_id INTEGER, pay_sub_type INTEGER, begin_transfer_time INTEGER, last_modified_time INTEGER);
             INSERT INTO transferTable VALUES ('tr_01', 'chatroom_01@chatroom', 'wxid_bob', 'wxid_owner', 5010, 3, 1700000300, 1700000350);",
        )?;
    }
    encrypt_sqlite_file(&plain_gen, &db_storage.join("general/general.db"), &raw_key)?;

    // 1d. Build sns/sns.db with a Moments post referencing an article link.
    let plain_sns = tmp.path().join("p_sns.db");
    {
        let c = create_reserved_sqlite_db(&plain_sns)?;
        c.execute_batch(
            "PRAGMA page_size = 4096;
             CREATE TABLE SnsTimeLine(tid INTEGER, user_name TEXT, content TEXT);",
        )?;
        let sns_xml = r#"<TimelineObject><id>145001</id><username>wxid_bob</username><createTime>1700000400</createTime><contentDesc>朋友圈离线采集测试</contentDesc><location poiName="西湖" city="杭州"/><ContentObject><title>朋友圈分享文章</title><contentUrl>https://mp.weixin.qq.com/s?__biz=BIZ2&amp;mid=88&amp;idx=1&amp;sn=xyz</contentUrl></ContentObject></TimelineObject>"#;
        c.execute(
            "INSERT INTO SnsTimeLine VALUES (145001, 'wxid_bob', ?1)",
            [sns_xml],
        )?;
    }
    encrypt_sqlite_file(&plain_sns, &db_storage.join("sns/sns.db"), &raw_key)?;

    // 2. Build media_0.db with a SILK voice blob.
    let plain_media = tmp.path().join("p_media.db");
    {
        let c = create_reserved_sqlite_db(&plain_media)?;
        c.execute_batch(
            "PRAGMA page_size = 4096;
             CREATE TABLE VoiceInfo(chat_name_id INTEGER, svr_id INTEGER, voice_data BLOB);",
        )?;
        c.execute(
            "INSERT INTO VoiceInfo VALUES (1, 5002, ?1)",
            [b"\x02#!SILK_V3synthetic-voice-payload".as_slice()],
        )?;
    }
    encrypt_sqlite_file(
        &plain_media,
        &db_storage.join("message/media_0.db"),
        &raw_key,
    )?;

    // 3. Build hardlink.db pointing img_md5 to thumb + future original.
    let plain_hl = tmp.path().join("p_hl.db");
    {
        let c = create_reserved_sqlite_db(&plain_hl)?;
        c.execute_batch(&format!(
            "PRAGMA page_size = 4096;
             CREATE TABLE dir2id(username TEXT);
             INSERT INTO dir2id(rowid, username) VALUES (1, 'd1'), (2, 'd2');
             CREATE TABLE image_hardlink_info_v4(md5 TEXT, file_name TEXT, dir1 INTEGER, dir2 INTEGER);
             INSERT INTO image_hardlink_info_v4 VALUES ('{img_md5}', 'pic_t.dat', 1, 2);
             INSERT INTO image_hardlink_info_v4 VALUES ('{img_md5}', 'pic_h.dat', 1, 2);"
        ))?;
    }
    encrypt_sqlite_file(
        &plain_hl,
        &db_storage.join("hardlink/hardlink.db"),
        &raw_key,
    )?;

    // 4. Build message_0.db (text + voice + image whose file is NOT yet written -> quality='none').
    let plain_msg = tmp.path().join("p_msg.db");
    {
        let c = create_reserved_sqlite_db(&plain_msg)?;
        c.execute_batch(&format!(
            "PRAGMA page_size = 4096;
             CREATE TABLE \"{room_tbl}\" (
               local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
               local_type INTEGER, create_time INTEGER, message_content BLOB,
               packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER
             );"
        ))?;
        c.execute(
            &format!(
                "INSERT INTO \"{room_tbl}\" VALUES (1, 10, 5001, 1, 1700000100, ?1, NULL, 4, 0)"
            ),
            ["wxid_bob:\n微信4.2.1本地加密库解密成功"],
        )?;
        c.execute(
            &format!(
                "INSERT INTO \"{room_tbl}\" VALUES (2, 11, 5002, 34, 1700000105, '', NULL, 4, 0)"
            ),
            [],
        )?;
        let packed = encode_proto_packed_image_md5(img_md5);
        let recent_ts = wx_db::db::now_ms() / 1000 - 300;
        c.execute(
            &format!(
                "INSERT INTO \"{room_tbl}\" VALUES (3, 12, 5003, 3, {recent_ts}, '', ?1, 4, 0)"
            ),
            [packed],
        )?;
    }
    encrypt_sqlite_file(
        &plain_msg,
        &db_storage.join("message/message_0.db"),
        &raw_key,
    )?;

    // 5. Build biz_message_0.db with a 2-item official-account push.
    let plain_biz = tmp.path().join("p_biz.db");
    {
        let c = create_reserved_sqlite_db(&plain_biz)?;
        c.execute_batch(&format!(
            "PRAGMA page_size = 4096;
             CREATE TABLE \"{biz_tbl}\" (
               local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
               local_type INTEGER, create_time INTEGER, message_content TEXT,
               packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER
             );"
        ))?;
        let push_xml = r#"<msg><appmsg><mmreader><category>
            <item><title>头图文章</title><url>https://mp.weixin.qq.com/s?__biz=BIZ1&amp;mid=77&amp;idx=1&amp;sn=abc</url></item>
            <item><title>次条文章</title><url>https://mp.weixin.qq.com/s?__biz=BIZ1&amp;mid=77&amp;idx=2&amp;sn=def</url></item>
        </category></mmreader></appmsg></msg>"#;
        c.execute(
            &format!(
                "INSERT INTO \"{biz_tbl}\" VALUES (1, 20, 6001, 49, 1700000200, ?1, NULL, 4, 0)"
            ),
            [push_xml],
        )?;
    }
    encrypt_sqlite_file(
        &plain_biz,
        &db_storage.join("message/biz_message_0.db"),
        &raw_key,
    )?;

    // Run read-only doctor first.
    let doc = wechat::doctor(&wx_dir, "wxid_owner", &raw_key)?;
    assert_eq!(doc.shards_found, 3);
    assert_eq!(doc.shards_decrypted, 3);
    assert!(doc.errors.is_empty());

    // First standalone collect: image is missing on disk -> tracked in pending_upgrades (quality='none').
    let arch_root = tmp.path().join("archive");
    let mut db = ArchiveDb::init(&arch_root, "owner")?;
    let state_path = tmp.path().join("state.json");
    let rep1 =
        wechat::collect_standalone(&wx_dir, "wxid_owner", &raw_key, &state_path, &mut db, None)?;
    assert!(rep1.records_extracted >= 7);

    // Search collected Chinese text immediately!
    let sres = search::search_messages(
        &db,
        &MessageSearchQuery {
            text: "微信4.2.1".into(),
            limit: 10,
            ..Default::default()
        },
    )?;
    assert_eq!(sres.total, 1);
    assert_eq!(sres.hits[0].sender, "wxid_bob");

    // Verify 3 official-account articles queued as pending (2 from biz push + 1 shared in Moments)!
    let pending_articles: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM articles WHERE capture_state = 'pending'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(pending_articles, 3);

    // Verify avatar, announcement, transfer, and moment were collected!
    let bob_avatar: Option<String> = db.conn().query_row(
        "SELECT avatar_sha256 FROM contacts WHERE handle = 'wxid_bob'",
        [],
        |r| r.get(0),
    )?;
    assert!(bob_avatar.is_some());
    let ann: Option<String> = db.conn().query_row(
        "SELECT announcement FROM contacts WHERE handle = 'chatroom_01@chatroom'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(ann.as_deref(), Some("每周三代码评审"));
    assert_eq!(db.list_moments(None, 10)?.len(), 1);
    assert_eq!(db.list_transfers(10)?.len(), 1);

    // Verify image message is currently quality = 'none'.
    let q_before: String = db.conn().query_row(
        "SELECT ma.quality FROM message_attachments ma JOIN messages m ON m.id = ma.message_id WHERE m.server_id = 5003",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(q_before, "none");

    // Now simulate user opening HD image in WeChat -> XOR-encoded JPEG `pic_h.dat` appears on disk!
    let jpeg = [
        0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0xFF, 0xD9,
    ];
    let xor_jpeg: Vec<u8> = jpeg.iter().map(|b| b ^ 0x29).collect();
    fs::write(attach_dir.join("pic_h.dat"), &xor_jpeg)?;

    let _rep2 =
        wechat::collect_standalone(&wx_dir, "wxid_owner", &raw_key, &state_path, &mut db, None)?;
    let q_after: String = db.conn().query_row(
        "SELECT ma.quality FROM message_attachments ma JOIN messages m ON m.id = ma.message_id WHERE m.server_id = 5003",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        q_after, "original",
        "none -> original upgrade must fire automatically on next tick"
    );

    // Schema-change fail-closed check: corrupt column layout in message_0.db -> must return Err!
    let bad_msg = tmp.path().join("p_bad_msg.db");
    {
        let c = create_reserved_sqlite_db(&bad_msg)?;
        c.execute_batch(&format!(
            "PRAGMA page_size = 4096;
             CREATE TABLE \"{room_tbl}\" (local_id INTEGER PRIMARY KEY, totally_new_col TEXT);"
        ))?;
    }
    encrypt_sqlite_file(&bad_msg, &db_storage.join("message/message_0.db"), &raw_key)?;
    let err = wechat::collect_standalone(
        &wx_dir,
        "wxid_owner",
        &raw_key,
        &state_path,
        &mut db,
        Some(0),
    );
    assert!(err.is_err(), "schema change must abort fail-closed");

    Ok(())
}
