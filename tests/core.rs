use std::{collections::BTreeMap, fs};

use anyhow::Result;
use wx_db::{
    contacts::ContactIndex,
    db::{
        ArchiveDb, ArticleInput, AttachmentInput, BlobInput, ContactInput, EmoticonInput,
        EmoticonPackageInput, FriendRequestInput, IngestRecord, MessageInput, MomentInput,
        MomentNotificationInput, RoomMembersInput, SessionMetaInput, SolitaireInput, TransferInput,
    },
    objects,
    search::{self, ArticleSearchQuery, MessageSearchQuery},
};

#[test]
fn monotonic_upserts_recall_backfill_and_quality_lattice() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "owner")?;

    let thumb_bytes = b"thumbnail-bytes";
    let orig_bytes = b"full-original-image-bytes";
    let (thumb_sha, thumb_len) = objects::put_bytes(db.paths(), thumb_bytes)?;
    let (orig_sha, orig_len) = objects::put_bytes(db.paths(), orig_bytes)?;

    // 1. Initial local message without server_id, with thumbnail attachment.
    db.ingest_batch(&[
        IngestRecord::Contact(ContactInput {
            handle: "wxid_alice".into(),
            kind: "person".into(),
            alias_id: Some("alice_id".into()),
            nickname: Some("陈晓明".into()),
            remark: Some("老陈".into()),
            avatar_sha256: None,
            room_nicknames: vec![("room_1".into(), "群主陈".into())],
            ..Default::default()
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "loc:b1:room_1:42".into(),
            source_key: Some("b1:room_1:42".into()),
            room_id: "room_1".into(),
            sender: "wxid_alice".into(),
            server_id: None,
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_700_000_000,
            sort_seq: 100,
            outgoing: false,
            recalled: false,
            text: "报销单原图已发 iPhone手机".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: r#"{"orig":true}"#.into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "thumb".into(),
                blob_sha256: Some(thumb_sha.clone()),
                thumb_sha256: Some(thumb_sha.clone()),
                bytes: Some(thumb_len),
                mime: Some("image/jpeg".into()),
                filename: None,
                duration_ms: None,
                width: Some(120),
                height: Some(90),
            }],
        }),
    ])?;

    // 2. Late server_id backfill + original image upgrade + owner annotation.
    db.ingest_batch(&[IngestRecord::Message(MessageInput {
        msg_key: "srv:room_1:9001".into(),
        source_key: Some("b1:room_1:42".into()),
        room_id: "room_1".into(),
        sender: "wxid_alice".into(),
        server_id: Some(9001),
        msg_type: 3,
        sub_type: 0,
        sent_ts: 1_700_000_000,
        sort_seq: 100,
        outgoing: false,
        recalled: false,
        text: "报销单原图已发 iPhone手机".into(),
        reply_to_key: None,
        forwarded_json: None,
        recall_target_server_id: None,
        raw_json: r#"{"backfilled":true}"#.into(),
        attachments: vec![AttachmentInput {
            slot: "main".into(),
            role: "image".into(),
            quality: "original".into(),
            blob_sha256: Some(orig_sha.clone()),
            thumb_sha256: None,
            bytes: Some(orig_len),
            mime: Some("image/jpeg".into()),
            filename: None,
            duration_ms: None,
            width: Some(1920),
            height: Some(1080),
        }],
    })])?;

    let msg_count: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
    assert_eq!(
        msg_count, 1,
        "late server_id backfill must upgrade in place"
    );

    let msg_id: i64 = db.conn().query_row(
        "SELECT id FROM messages WHERE msg_key = 'srv:room_1:9001'",
        [],
        |r| r.get(0),
    )?;
    db.set_annotation(
        "message",
        msg_id,
        Some(Some("重点凭证")),
        Some(&["合同".into()]),
    )?;

    // 3. Independent recall notice (msg_type 10002) AND a late thumbnail downgrade attempt.
    db.ingest_batch(&[
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_1:9002".into(),
            source_key: None,
            room_id: "room_1".into(),
            sender: "system".into(),
            server_id: Some(9002),
            msg_type: 10002,
            sub_type: 0,
            sent_ts: 1_700_000_010,
            sort_seq: 101,
            outgoing: false,
            recalled: false,
            text: "老陈撤回了一条消息".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: r#"<sysmsg><revokemsg><newmsgid>9001</newmsgid></revokemsg></sysmsg>"#.into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_1:9001".into(),
            source_key: Some("b1:room_1:42".into()),
            room_id: "room_1".into(),
            sender: "wxid_alice".into(),
            server_id: Some(9001),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_700_000_000,
            sort_seq: 100,
            outgoing: false,
            recalled: true,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "thumb".into(),
                blob_sha256: Some(thumb_sha.clone()),
                thumb_sha256: None,
                bytes: Some(thumb_len),
                mime: None,
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            }],
        }),
    ])?;

    let ctx = db.message_context(msg_id, 5, 5)?;
    let target = ctx.iter().find(|m| m.id == msg_id).expect("target message");
    assert!(target.recalled, "recall flag must be set");
    assert_eq!(
        target.text, "报销单原图已发 iPhone手机",
        "recalled message must retain original text"
    );
    assert_eq!(target.note.as_deref(), Some("重点凭证"));
    assert_eq!(target.attachments[0].quality, "original");
    assert_eq!(
        target.attachments[0].blob_sha256.as_deref(),
        Some(orig_sha.as_str()),
        "thumbnail must never downgrade an original"
    );

    // 4. Rename contact; old nickname stays searchable in ContactIndex.
    db.ingest_batch(&[IngestRecord::Contact(ContactInput {
        handle: "wxid_alice".into(),
        kind: "person".into(),
        alias_id: None,
        nickname: Some("陈新名".into()),
        remark: Some("陈总".into()),
        ..Default::default()
    })])?;
    let cidx = ContactIndex::load(db.conn())?;
    assert_eq!(cidx.search("chenxiaoming", None, 5)[0].handle, "wxid_alice");
    assert_eq!(cidx.search("cxm", None, 5)[0].handle, "wxid_alice");
    assert_eq!(
        cidx.search("群主陈", Some("room_1"), 5)[0].handle,
        "wxid_alice"
    );

    // 5. Article monotonic protection: complete body survives later 404/deleted.
    let (html_sha, _) = objects::put_bytes(db.paths(), b"<html><body>Complete</body></html>")?;
    db.ingest_batch(&[IngestRecord::Article(ArticleInput {
        canonical_key: "mp:biz1:mid1:1".into(),
        publisher_id: "gh_press".into(),
        publisher_name: Some("Signal Desk".into()),
        title: Some("离线存档指南".into()),
        author: Some("Lin".into()),
        published_ts: Some(1_700_000_000),
        canonical_url: "https://mp.weixin.qq.com/s?__biz=biz1&mid=mid1&idx=1".into(),
        capture_state: "complete".into(),
        html_sha256: Some(html_sha.clone()),
        body_text: "完整离线正文 Rust 存档".into(),
        assets: BTreeMap::new(),
        force: false,
        ref_msg_key: Some("srv:room_1:9001".into()),
        ref_item_index: 0,
    })])?;
    db.ingest_batch(&[IngestRecord::Article(ArticleInput {
        canonical_key: "mp:biz1:mid1:1".into(),
        publisher_id: "gh_press".into(),
        publisher_name: None,
        title: None,
        author: None,
        published_ts: None,
        canonical_url: "https://mp.weixin.qq.com/s?__biz=biz1&mid=mid1&idx=1".into(),
        capture_state: "deleted".into(),
        html_sha256: None,
        body_text: String::new(),
        assets: BTreeMap::new(),
        force: false,
        ref_msg_key: None,
        ref_item_index: 0,
    })])?;

    let (state, body): (String, String) = db.conn().query_row(
        "SELECT capture_state, body_text FROM articles WHERE canonical_key = 'mp:biz1:mid1:1'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(state, "complete");
    assert_eq!(body, "完整离线正文 Rust 存档");

    // 6. Unified Tantivy incremental sync & full symlink-swapped rebuild.
    search::sync_dirty(&db)?;
    let ro = ArchiveDb::open_readonly(tmp.path())?;
    let mres = search::search_messages(
        &ro,
        &MessageSearchQuery {
            text: "iPhone手".into(),
            limit: 10,
            ..Default::default()
        },
    )?;
    assert_eq!(mres.total, 1);
    assert_eq!(mres.facets.room.get("room_1"), Some(&1));

    let ares = search::search_articles(
        &ro,
        &ArticleSearchQuery {
            text: "离线存档".into(),
            limit: 10,
            ..Default::default()
        },
    )?;
    assert_eq!(ares.total, 1);

    let rep = search::rebuild(&db)?;
    assert_eq!(rep.messages_indexed, 2);
    assert_eq!(rep.articles_indexed, 1);
    assert!(fs::symlink_metadata(db.paths().tantivy_link())?
        .file_type()
        .is_symlink());

    Ok(())
}

#[test]
fn same_image_ocr_incoming_verify_snapshot_repair_and_purge() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "owner")?;

    // Stage files into incoming/ just like rsync does.
    let img1_bytes = b"image-one-payload";
    let img2_bytes = b"image-two-payload";
    let img1_sha = objects::sha256_bytes(img1_bytes);
    let img2_sha = objects::sha256_bytes(img2_bytes);
    for (sha, data) in [
        (&img1_sha, img1_bytes.as_slice()),
        (&img2_sha, img2_bytes.as_slice()),
    ] {
        let p = objects::incoming_path(db.paths(), sha)?;
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(&p, data)?;
    }

    // Message 1 has "报销" and "发票" split across TWO different images.
    // Message 2 has BOTH "报销" and "发票" inside img1 (shared with an article's assets_json).
    let mut assets = BTreeMap::new();
    assets.insert("https://mmbiz.qpic.cn/shared".into(), img1_sha.clone());

    db.ingest_batch(&[
        IngestRecord::Blob(BlobInput {
            sha256: img1_sha.clone(),
            bytes: Some(img1_bytes.len() as u64),
            mime: Some("image/png".into()),
            media_kind: Some("image".into()),
            ocr_text: Some("差旅报销电子发票".into()),
            transcript_text: None,
            transcript_segments_json: None,
            enrich_model: Some("vision-1".into()),
        }),
        IngestRecord::Blob(BlobInput {
            sha256: img2_sha.clone(),
            bytes: Some(img2_bytes.len() as u64),
            mime: Some("image/png".into()),
            media_kind: Some("image".into()),
            ocr_text: Some("纯报销单".into()),
            transcript_text: None,
            transcript_segments_json: None,
            enrich_model: Some("vision-1".into()),
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r1:1".into(),
            source_key: None,
            room_id: "r1".into(),
            sender: "u1".into(),
            server_id: Some(1),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 100,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "img1".into(),
                role: "image".into(),
                quality: "original".into(),
                blob_sha256: Some(img1_sha.clone()),
                thumb_sha256: None,
                bytes: None,
                mime: None,
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            }],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r1:2".into(),
            source_key: None,
            room_id: "r1".into(),
            sender: "u1".into(),
            server_id: Some(2),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 101,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "img2".into(),
                role: "image".into(),
                quality: "original".into(),
                blob_sha256: Some(img2_sha.clone()),
                thumb_sha256: None,
                bytes: None,
                mime: None,
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            }],
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:shared:1:1".into(),
            publisher_id: "gh_1".into(),
            publisher_name: None,
            title: Some("Shared Asset".into()),
            author: None,
            published_ts: Some(102),
            canonical_url: "https://mp.weixin.qq.com/s/shared".into(),
            capture_state: "complete".into(),
            html_sha256: None,
            body_text: "body".into(),
            assets,
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
    ])?;
    search::sync_dirty(&db)?;

    // Same-image OCR matches only message 1.
    let res = search::search_messages(
        &db,
        &MessageSearchQuery {
            text: "报销 发票".into(),
            same_image: true,
            limit: 10,
            ..Default::default()
        },
    )?;
    assert_eq!(res.total, 1);
    assert_eq!(res.hits[0].msg_key, "srv:r1:1");

    // Simulate bit-rot on img2, verify -> snapshot (with existing target file!) -> repair.
    let img2_obj = objects::object_path(db.paths(), &img2_sha)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&img2_obj, fs::Permissions::from_mode(0o644))?;
    }
    fs::write(&img2_obj, b"CORRUPTED-PAYLOAD")?;
    let vrep = objects::verify_all(&db)?;
    assert_eq!(vrep.corrupt, vec![img2_sha.clone()]);

    let snap_dest = tmp.path().join("snap/archive.db");
    let excl = tmp.path().join("snap/corrupt.exclude");
    fs::create_dir_all(snap_dest.parent().unwrap())?;
    fs::write(&snap_dest, b"stale-previous-snapshot")?;
    let srep = db.snapshot(&snap_dest, Some(&excl))?;
    assert_eq!(srep.corrupt_excluded, 1);
    assert!(fs::read_to_string(&excl)?.contains(&img2_sha));

    let good_copy = tmp.path().join("restored-img2");
    fs::write(&good_copy, img2_bytes)?;
    let rrep = objects::repair_blob(&db, &good_copy)?;
    assert_eq!(rrep.sha256, img2_sha);
    assert!(rrep.parked_suspect.is_some());
    assert!(objects::verify_all(&db)?.corrupt.is_empty());

    // Purge message 1 with blocklist: img1 is STILL referenced by article_assets -> MUST survive!
    let msg1_id: i64 = db.conn().query_row(
        "SELECT id FROM messages WHERE msg_key = 'srv:r1:1'",
        [],
        |r| r.get(0),
    )?;
    let prep = db.purge_record("message", msg1_id, true, false)?;
    assert!(
        prep.deleted_blobs.is_empty(),
        "img1 shared in articles.assets_json must NOT be deleted"
    );
    assert!(objects::object_path(db.paths(), &img1_sha)?.exists());

    // Attempting to re-ingest purged msg_key is blocked by purge_blocklist.
    let st = db.ingest_batch(&[IngestRecord::Message(MessageInput {
        msg_key: "srv:r1:1".into(),
        source_key: None,
        room_id: "r1".into(),
        sender: "u1".into(),
        server_id: Some(1),
        msg_type: 1,
        sub_type: 0,
        sent_ts: 100,
        sort_seq: 1,
        outgoing: false,
        recalled: false,
        text: "resurrected?".into(),
        reply_to_key: None,
        forwarded_json: None,
        recall_target_server_id: None,
        raw_json: "{}".into(),
        attachments: vec![],
    })])?;
    assert_eq!(st.messages_upserted, 0);
    assert_eq!(st.skipped_blocklisted, 1);

    // Purge blob img2 directly: deletes file, marks purged, verify stays clean.
    let pblob = db.purge_blob(&img2_sha, "junk video", true)?;
    assert!(pblob.restic_command.contains("restic rewrite --exclude"));
    assert!(!objects::object_path(db.paths(), &img2_sha)?.exists());
    assert!(objects::verify_all(&db)?.missing.is_empty());

    Ok(())
}

#[test]
fn ingest_record_jsonl_roundtrip_has_no_tag_collision() -> Result<()> {
    let contact = IngestRecord::Contact(ContactInput {
        handle: "wxid_demo".into(),
        kind: "group".into(),
        alias_id: Some("demo".into()),
        nickname: Some("测试群".into()),
        announcement: Some("群规：禁止刷屏".into()),
        ..Default::default()
    });
    let json = serde_json::to_string(&contact)?;
    let decoded: IngestRecord = serde_json::from_str(&json)?;
    match decoded {
        IngestRecord::Contact(c) => {
            assert_eq!(c.handle, "wxid_demo");
            assert_eq!(c.kind, "group");
            assert_eq!(c.announcement.as_deref(), Some("群规：禁止刷屏"));
        }
        _ => panic!("expected Contact"),
    }
    Ok(())
}

#[test]
fn moments_transfers_avatars_announcements_and_reparse_messages() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "owner")?;

    let (avatar_sha, _) = objects::put_bytes(db.paths(), b"fake-jpeg-avatar-payload")?;
    let (sns_img_sha, _) = objects::put_bytes(db.paths(), b"fake-sns-moment-photo")?;

    let finder_xml = r#"<msg><appmsg><type>51</type><finderFeed><nickname>架构周刊</nickname><desc>Rust 单文件归档实战</desc></finderFeed></appmsg></msg>"#;
    let raw_finder = serde_json::json!({"content": finder_xml}).to_string();

    let records = vec![
        IngestRecord::Contact(ContactInput {
            handle: "wxid_bob".into(),
            kind: "person".into(),
            nickname: Some("老鲍".into()),
            remark: Some("鲍同学".into()),
            avatar_sha256: Some(avatar_sha.clone()),
            signature: Some("保持好奇".into()),
            region: Some("CN 浙江 杭州".into()),
            labels_json: Some(serde_json::json!(["同事", "骑行"]).to_string()),
            ..Default::default()
        }),
        IngestRecord::Contact(ContactInput {
            handle: "room_ann@chatroom".into(),
            kind: "group".into(),
            nickname: Some("公告群".into()),
            avatar_sha256: Some(avatar_sha.clone()),
            announcement: Some("周五 18:00 聚餐".into()),
            announcement_editor: Some("wxid_bob".into()),
            announcement_ts: Some(1_700_009_000),
            owner: Some("wxid_bob".into()),
            ..Default::default()
        }),
        IngestRecord::RoomMembers(RoomMembersInput {
            room_id: "room_ann@chatroom".into(),
            members: vec![("wxid_bob".into(), Some("群主老鲍".into()))],
        }),
        IngestRecord::SessionMeta(SessionMetaInput {
            room_id: "room_ann@chatroom".into(),
            is_hidden: false,
            draft: Some("待发草稿".into()),
        }),
        IngestRecord::FriendRequest(FriendRequestInput {
            username: "wxid_bob".into(),
            req_type: Some(1),
            ts: 1_700_001_000,
            content: Some("你好，我是老鲍".into()),
            is_sender: false,
            scene: Some(14),
            remark: Some("鲍同学".into()),
            labels_json: Some(serde_json::json!(["同事"]).to_string()),
        }),
        IngestRecord::MomentNotification(MomentNotificationInput {
            local_id: 77,
            feed_id: Some("145000000000000001".into()),
            notif_type: Some(2),
            ts: 1_700_020_200,
            from_user: Some("wxid_bob".into()),
            from_nick: Some("老鲍".into()),
            to_user: None,
            to_nick: None,
            content: Some("赞！".into()),
        }),
        IngestRecord::Solitaire(SolitaireInput {
            sid: "sol_01".into(),
            room_id: Some("room_ann@chatroom".into()),
            title: Some("周五聚餐接龙".into()),
            header: Some("#接龙 周五聚餐".into()),
            footer: None,
            content: "1. 老鲍\n2. 主人".into(),
            active_ts: Some(1_700_016_000),
        }),
        IngestRecord::EmoticonPackage(EmoticonPackageInput {
            package_id: "com.tencent.pkg1".into(),
            name: Some("经典小黄脸".into()),
            author: Some("WeChat".into()),
            introduction: Some("测试表情包".into()),
            copyright: None,
            icon_url: None,
            panel_url: None,
            install_ts: Some(1_700_000_100),
        }),
        IngestRecord::Emoticon(EmoticonInput {
            md5: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            package_id: Some("com.tencent.pkg1".into()),
            caption: Some("开心".into()),
            emoticon_type: Some(1),
            blob_sha256: Some(avatar_sha.clone()),
            cdn_url: None,
            thumb_url: None,
            encrypt_url: None,
            aes_key: None,
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_ann@chatroom:10".into(),
            source_key: None,
            room_id: "room_ann@chatroom".into(),
            sender: "wxid_bob".into(),
            server_id: Some(10),
            msg_type: 49,
            sub_type: 51,
            sent_ts: 1_700_010_000,
            sort_seq: 10,
            outgoing: false,
            recalled: false,
            text: finder_xml.into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: raw_finder,
            attachments: vec![],
        }),
        IngestRecord::Moment(MomentInput {
            tid: "145000000000000001".into(),
            author: "wxid_bob".into(),
            posted_ts: 1_700_020_000,
            text: "周末在杭州西湖骑行真舒服".into(),
            location: Some("杭州·西湖".into()),
            link_title: Some("西湖骑行路线".into()),
            link_url: Some("https://mp.weixin.qq.com/s/demo".into()),
            media_json: Some(
                serde_json::json!([{"kind":"image","blob_sha256":sns_img_sha}]).to_string(),
            ),
            likes_json: Some(
                serde_json::json!([{"username":"wxid_bob","nickname":"老鲍"}]).to_string(),
            ),
            comments_json: Some(
                serde_json::json!([{"username":"wxid_bob","nickname":"老鲍","content":"风景太赞了","ts":1700020100}])
                    .to_string(),
            ),
            raw_xml: "<TimelineObject/>".into(),
        }),
        IngestRecord::Transfer(TransferInput {
            transfer_id: "tr_1001".into(),
            kind: "transfer".into(),
            room_id: Some("room_ann@chatroom".into()),
            payer: Some("wxid_bob".into()),
            receiver: Some("owner".into()),
            server_id: Some(11),
            status_code: Some(3),
            begin_ts: Some(1_700_015_000),
            modified_ts: Some(1_700_015_060),
            raw_json: None,
        }),
    ];

    // Verify JSONL roundtrip for all new record variants too.
    for r in &records {
        let s = serde_json::to_string(r)?;
        let _: IngestRecord = serde_json::from_str(&s)?;
    }

    let stats = db.ingest_batch(&records)?;
    assert_eq!(stats.moments_upserted, 1);
    assert_eq!(stats.transfers_upserted, 1);

    // Reparse existing raw XML video-channel message into readable display text.
    let reparsed = db.reparse_existing_messages()?;
    assert_eq!(reparsed, 1);
    let msg_text: String = db.conn().query_row(
        "SELECT text FROM messages WHERE msg_key = 'srv:room_ann@chatroom:10'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(msg_text, "[视频号] 架构周刊: Rust 单文件归档实战");

    // Verify rooms include avatar + announcement.
    let rooms = db.list_rooms(20)?;
    assert_eq!(rooms[0].avatar_sha256.as_deref(), Some(avatar_sha.as_str()));
    assert_eq!(rooms[0].announcement.as_deref(), Some("周五 18:00 聚餐"));

    // Verify Moments Tantivy indexing, search, and full rebuild.
    search::sync_dirty(&db)?;
    let ro = ArchiveDb::open_readonly(tmp.path())?;
    let reader = search::SearchReader::open(ro.paths(), &ro.meta().archive_uid)?;
    let hits = reader.search_moments(&ro, "西湖骑行", 10)?;
    assert_eq!(hits.total, 1);
    assert_eq!(hits.hits[0].author_name, "鲍同学");
    assert_eq!(
        hits.hits[0].author_avatar.as_deref(),
        Some(avatar_sha.as_str())
    );

    let reb = search::rebuild(&db)?;
    assert_eq!(reb.moments_indexed, 1);
    assert_eq!(db.status_summary()?.moments, 1);
    assert_eq!(db.list_transfers(10)?.len(), 1);
    assert_eq!(db.list_room_members("room_ann@chatroom")?.len(), 1);
    assert!(db.list_room_members("room_ann@chatroom")?[0].is_owner);
    let prof = db.contact_profile("wxid_bob")?.expect("profile");
    assert_eq!(prof.signature.as_deref(), Some("保持好奇"));
    assert_eq!(prof.shared_rooms.len(), 1);
    assert_eq!(db.list_emoticon_packages()?.len(), 1);
    assert_eq!(db.list_emoticons(None, 10)?.len(), 1);
    assert_eq!(db.list_solitaires(10)?.len(), 1);
    assert_eq!(db.list_friend_requests(10)?.len(), 1);
    assert_eq!(db.list_moment_notifications(10)?.len(), 1);
    assert!(
        rooms[0].pinned_ts.is_none(),
        "SessionMeta ingest must not auto-pin conversations"
    );
    assert_eq!(rooms[0].draft.as_deref(), Some("待发草稿"));
    assert_eq!(rooms[0].member_count, 1);

    Ok(())
}

#[test]
fn in_place_recall_overwrite_preserves_original_content_and_metadata() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "personal")?;

    let (img_sha, img_len) = objects::put_bytes(db.paths(), b"original-image-bytes")?;

    // 1. Archive original messages before recall: a text message, an outgoing text message,
    //    and an image message with empty text.
    db.ingest_batch(&[
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_r:1001".into(),
            source_key: Some("b1:room_r:1".into()),
            room_id: "room_r".into(),
            sender: "wxid_alice".into(),
            server_id: Some(1001),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_001,
            sort_seq: 10,
            outgoing: false,
            recalled: false,
            text: "机密报价 8800 元".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: r#"{"msg_type":1,"content":"机密报价 8800 元"}"#.into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_r:1002".into(),
            source_key: Some("b1:room_r:2".into()),
            room_id: "room_r".into(),
            sender: "wxid_me".into(),
            server_id: Some(1002),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_002,
            sort_seq: 11,
            outgoing: true,
            recalled: false,
            text: "我发的待撤回消息".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: r#"{"msg_type":1,"content":"我发的待撤回消息"}"#.into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_r:1003".into(),
            source_key: Some("b1:room_r:3".into()),
            room_id: "room_r".into(),
            sender: "wxid_alice".into(),
            server_id: Some(1003),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_700_000_003,
            sort_seq: 12,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: r#"{"msg_type":3,"content":"<msg><img/></msg>"}"#.into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "original".into(),
                blob_sha256: Some(img_sha.clone()),
                thumb_sha256: None,
                bytes: Some(img_len),
                mime: Some("image/jpeg".into()),
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            }],
        }),
    ])?;

    // 2. Simulate WeChat 4.2.1 in-place recall overwrites (even if an older collector sends recalled=false):
    //    - 1001: overwritten to msg_type=10002 with <revokemsg> XML and same server_id
    //    - 1002: overwritten to msg_type=10000 plain text with server_id cleared to 0 (matched via source_key)
    //    - 1003: image row overwritten to msg_type=10002 recall notice text
    //    - 1004: independent recall notice targeting 1001, re-ingested twice
    let independent_notice = IngestRecord::Message(MessageInput {
        msg_key: "srv:room_r:1004".into(),
        source_key: Some("b1:room_r:4".into()),
        room_id: "room_r".into(),
        sender: String::new(),
        server_id: Some(1004),
        msg_type: 10002,
        sub_type: 0,
        sent_ts: 1_700_000_020,
        sort_seq: 13,
        outgoing: false,
        recalled: false,
        text: "\"Alice\" 撤回了一条消息".into(),
        reply_to_key: None,
        forwarded_json: None,
        recall_target_server_id: Some(1001),
        raw_json: r#"{"msg_type":10002,"content":"<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>1001</newmsgid></revokemsg></sysmsg>"}"#.into(),
        attachments: vec![],
    });
    db.ingest_batch(&[
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_r:1001".into(),
            source_key: Some("b1:room_r:1".into()),
            room_id: "room_r".into(),
            sender: "system".into(),
            server_id: Some(1001),
            msg_type: 10002,
            sub_type: 0,
            sent_ts: 1_700_000_001,
            sort_seq: 10,
            outgoing: false,
            recalled: false,
            text: "\"Alice\" 撤回了一条消息".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: r#"{"msg_type":10002,"content":"<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>1001</newmsgid></revokemsg></sysmsg>"}"#.into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "loc:b1:room_r:2".into(),
            source_key: Some("b1:room_r:2".into()),
            room_id: "room_r".into(),
            sender: "system".into(),
            server_id: None,
            msg_type: 10000,
            sub_type: 0,
            sent_ts: 1_700_000_002,
            sort_seq: 11,
            outgoing: false,
            recalled: false,
            text: "你撤回了一条消息".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: r#"{"msg_type":10000,"content":"你撤回了一条消息"}"#.into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_r:1003".into(),
            source_key: Some("b1:room_r:3".into()),
            room_id: "room_r".into(),
            sender: String::new(),
            server_id: Some(1003),
            msg_type: 10002,
            sub_type: 0,
            sent_ts: 1_700_000_003,
            sort_seq: 12,
            outgoing: false,
            recalled: true,
            text: "\"Alice\" 撤回了一条消息".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: Some(1003),
            raw_json: r#"{"msg_type":10002,"content":"<revokemsg/>"}"#.into(),
            attachments: vec![],
        }),
        independent_notice.clone(),
        independent_notice,
    ])?;

    let (m1_id, m1_text, m1_recalled, m1_sender, m1_inline_raw): (i64, String, i64, String, String) =
        db.conn().query_row(
            "SELECT id, text, recalled, sender, raw_json FROM messages WHERE msg_key = 'srv:room_r:1001'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
    assert_eq!(m1_text, "机密报价 8800 元");
    assert_eq!(m1_recalled, 1);
    assert_eq!(m1_sender, "wxid_alice");
    assert_eq!(m1_inline_raw, "", "hot messages.raw_json must stay empty");
    let m1_raw = db.load_message_raw_json(m1_id)?.unwrap_or_default();
    assert!(m1_raw.contains("机密报价 8800 元"));

    let (m2_id, m2_key, m2_text, m2_recalled, m2_sender, m2_outgoing, m2_inline_raw): (
        i64,
        String,
        String,
        i64,
        String,
        i64,
        String,
    ) = db.conn().query_row(
        "SELECT id, msg_key, text, recalled, sender, outgoing, raw_json FROM messages WHERE source_key = 'b1:room_r:2'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
    )?;
    assert_eq!(
        m2_key, "srv:room_r:1002",
        "must never downgrade srv: key to loc:"
    );
    assert_eq!(m2_text, "我发的待撤回消息");
    assert_eq!(m2_recalled, 1);
    assert_eq!(m2_sender, "wxid_me");
    assert_eq!(m2_outgoing, 1);
    assert_eq!(m2_inline_raw, "");
    let m2_raw = db.load_message_raw_json(m2_id)?.unwrap_or_default();
    assert!(m2_raw.contains("我发的待撤回消息"));

    let (m3_id, m3_text, m3_recalled): (i64, String, i64) = db.conn().query_row(
        "SELECT id, text, recalled FROM messages WHERE msg_key = 'srv:room_r:1003'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(
        m3_text, "",
        "media row must not be polluted with recall notice text"
    );
    assert_eq!(m3_recalled, 1);
    let ctx = db.message_context(m3_id, 0, 0)?;
    assert_eq!(ctx[0].attachments.len(), 1);
    assert_eq!(
        ctx[0].attachments[0].blob_sha256.as_deref(),
        Some(img_sha.as_str())
    );

    let m4_recalled: i64 = db.conn().query_row(
        "SELECT recalled FROM messages WHERE msg_key = 'srv:room_r:1004'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        m4_recalled, 0,
        "independent recall notice itself must stay recalled=0"
    );

    Ok(())
}

#[test]
fn list_rooms_orders_by_latest_message_desc() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "personal")?;

    let mk_msg = |room: &str, id: i64, ts: i64| {
        IngestRecord::Message(MessageInput {
            msg_key: format!("srv:{room}:{id}"),
            source_key: None,
            room_id: room.into(),
            sender: "wxid_alice".into(),
            server_id: Some(id),
            msg_type: 1,
            sub_type: 0,
            sent_ts: ts,
            sort_seq: id,
            outgoing: false,
            recalled: false,
            text: format!("msg {id}"),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        })
    };

    db.ingest_batch(&[
        mk_msg("room_pinned_old", 1, 1_700_000_100),
        mk_msg("room_pinned_mid", 2, 1_700_000_500),
        mk_msg("room_unpinned_newest", 3, 1_700_000_900),
    ])?;
    db.set_room_pinned("room_pinned_old", true)?;
    db.set_room_pinned("room_pinned_mid", true)?;

    // SessionMeta updates (e.g. draft or hidden flag synced from WeChat) must neither add pins
    // nor overwrite manual Web UI pins.
    db.ingest_batch(&[
        IngestRecord::SessionMeta(SessionMetaInput {
            room_id: "room_pinned_old".into(),
            is_hidden: false,
            draft: Some("draft must not clear pin".into()),
        }),
        IngestRecord::SessionMeta(SessionMetaInput {
            room_id: "room_unpinned_newest".into(),
            is_hidden: false,
            draft: Some("draft must not pin".into()),
        }),
    ])?;

    let rooms = db.list_rooms(10)?;
    let ids: Vec<&str> = rooms.iter().map(|r| r.room_id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["room_pinned_mid", "room_pinned_old", "room_unpinned_newest"]
    );

    let (pinned_total, pinned_rooms) = db.list_rooms_page(None, true, 0, 10)?;
    assert_eq!(pinned_total, 2);
    let pinned_ids: Vec<&str> = pinned_rooms.iter().map(|r| r.room_id.as_str()).collect();
    assert_eq!(pinned_ids, vec!["room_pinned_mid", "room_pinned_old"]);

    // Verify manual pin / unpin toggling via set_room_pinned.
    let new_pin_ts = db.set_room_pinned("room_unpinned_newest", true)?;
    assert!(new_pin_ts.is_some_and(|t| t > 0));
    let cleared = db.set_room_pinned("room_pinned_old", false)?;
    assert!(cleared.is_none());
    let (pinned_total2, pinned_rooms2) = db.list_rooms_page(None, true, 0, 10)?;
    assert_eq!(pinned_total2, 2);
    let pinned_ids2: Vec<&str> = pinned_rooms2.iter().map(|r| r.room_id.as_str()).collect();
    assert_eq!(pinned_ids2, vec!["room_unpinned_newest", "room_pinned_mid"]);

    Ok(())
}
