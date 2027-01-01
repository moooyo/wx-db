use super::*;
use std::io;

#[test]
fn archive_writers_use_full_wal_sync_on_init_and_reopen() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    fn assert_full_wal(db: &ArchiveDb) -> Result<()> {
        let conn = db.conn();
        let journal_mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        let synchronous: i64 = conn.pragma_query_value(None, "synchronous", |r| r.get(0))?;
        assert_eq!(journal_mode, "wal");
        assert_eq!(synchronous, 2, "archive writers must use SQLite FULL");
        Ok(())
    }
    assert_full_wal(&ArchiveDb::init(tmp.path(), "test-owner")?)?;
    assert_full_wal(&ArchiveDb::open(tmp.path())?)?;
    Ok(())
}

#[test]
fn dense_link_pages_stop_before_scanning_the_room_history() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = ArchiveDb::init(tmp.path(), "test-owner")?;
    db.conn().execute_batch(
        "INSERT INTO articles (id, canonical_key, publisher_id, canonical_url, updated_ms)
         VALUES (1, 'a', 'p', 'https://example.test/a', 0);
         WITH RECURSIVE seq(id) AS (VALUES (1) UNION ALL SELECT id + 1 FROM seq WHERE id < 10000)
         INSERT INTO messages (id, msg_key, room_id, sender, msg_type, sub_type, sent_ts,
                               sort_seq, raw_json, updated_ms)
         SELECT id, 'msg' || id, 'dense', 'sender', 1, 0, id, 0, '{}', 0 FROM seq;
         INSERT INTO article_refs (article_id, message_id, room_id)
         SELECT 1, id, room_id FROM messages;",
    )?;

    let mut cursor = None;
    for first_id in [10_000, 9_980, 200] {
        if first_id == 200 {
            cursor = Some("201:0:201".to_owned());
        }
        // Abort any query that does work proportional to the 10,000-reference history.
        db.conn().progress_handler(30_000, Some(|| true));
        let page = db.list_room_media("dense", "link", cursor.as_deref(), 20, None, false);
        db.conn().progress_handler(0, None::<fn() -> bool>);
        let page = page?;
        let ids = page.items.iter().map(|it| it.message_id).collect::<Vec<_>>();
        assert_eq!(ids, (first_id - 19..=first_id).rev().collect::<Vec<_>>());
        assert!(page.items.iter().all(|it| it.article_id == Some(1)));
        assert_eq!(page.total, None);
        cursor = page.next_cursor;
        assert_eq!(cursor, Some(format!("{}:0:{}", first_id - 19, first_id - 19)));
    }
    Ok(())
}

#[test]
fn sparse_link_pages_merge_distinct_messages_in_timeline_order() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = ArchiveDb::init(tmp.path(), "test-owner")?;
    db.conn().execute_batch(
        "INSERT INTO articles (id, canonical_key, publisher_id, canonical_url, updated_ms)
         VALUES (1, 'a', 'p', 'https://example.test/a', 0),
                (2, 'b', 'p', 'https://example.test/b', 0),
                (3, 'c', 'p', 'https://example.test/c', 0);
         INSERT INTO messages (id, msg_key, room_id, sender, outgoing, msg_type, sub_type,
                               sent_ts, sort_seq, raw_json, updated_ms)
         VALUES (1, 'm1', 'sparse', 'alice', 0, 1, 0, 400, 0, '{}', 0),
                (2, 'm2', 'sparse', 'owner', 1, 49, 5, 400, 0, '{}', 0),
                (3, 'm3', 'sparse', 'alice', 0, 1, 0, 400, 1, '{}', 0),
                (4, 'm4', 'sparse', 'bob', 0, 49, 5, 200, 0, '{}', 0),
                (5, 'm5', 'elsewhere', 'bob', 0, 49, 5, 500, 0, '{}', 0),
                (6, 'm6', 'sparse', 'alice', 0, 1, 0, 150, 0, '{}', 0),
                (7, 'm7', 'sparse', 'alice', 0, 49, 5, 100, 0, '{}', 0);
         WITH RECURSIVE seq(id) AS (VALUES (8) UNION ALL SELECT id + 1 FROM seq WHERE id < 100)
         INSERT INTO messages (id, msg_key, room_id, sender, msg_type, sub_type, sent_ts,
                               sort_seq, raw_json, updated_ms)
         SELECT id, 'plain' || id, 'sparse', 'alice', 1, 0, 600 + id, 0, '{}', 0 FROM seq;
         INSERT INTO article_refs (article_id, message_id, item_index, room_id)
         VALUES (1, 1, 1, 'sparse'), (2, 1, 0, 'sparse'), (1, 2, 0, 'sparse'),
                (1, 3, 0, 'sparse'), (3, 3, 1, 'sparse'), (1, 5, 0, 'sparse'),
                (1, 6, 0, 'elsewhere'), (1, 7, 0, 'elsewhere');",
    )?;

    for (sender, expected) in [
        (None, vec![3, 2, 1, 4, 7]),
        (Some("alice"), vec![3, 1, 7]),
        (Some("self"), vec![2]),
        (Some("other"), vec![3, 1, 4, 7]),
        (Some("unknown"), vec![]),
    ] {
        let mut cursor = None;
        let mut ids = Vec::new();
        loop {
            let page = db.list_room_media("sparse", "link", cursor.as_deref(), 2, sender, true)?;
            if cursor.is_none() {
                assert_eq!(page.total, Some(expected.len()));
            } else {
                assert_eq!(page.total, None);
            }
            for item in page.items {
                if item.message_id == 1 {
                    assert_eq!(item.article_id, Some(2));
                } else if item.message_id == 7 {
                    assert!(item.article_id.is_none());
                }
                ids.push(item.message_id);
            }
            assert!(ids.len() <= expected.len(), "duplicate or excluded message");
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(ids, expected);
    }
    Ok(())
}

mod sysmsg_tests {
    use super::*;

    #[test]
    fn reparse_only_system_repairs_sysmsgtemplate_revokemsgcontent_and_wxid_placeholders() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        // Seed contact for $wxid_...$ resolution
        db.ingest_batch(&[IngestRecord::Contact(ContactInput {
            handle: "wxid_alice01".into(),
            kind: "person".into(),
            nickname: Some("Alice".into()),
            ..Default::default()
        })])?;

        // Seed broken legacy 10002 sysmsgtemplate + revokemsgcontent + 10000 hongbao wxid notice + normal text msg
        let raw_tmpl = serde_json::json!({
            "content": r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA["$username$"修改群名为“$remark$”]]></template><link_list><link name="username" type="link_profile"><memberlist><member><username><![CDATA[wxid_alice01]]></username><nickname><![CDATA[Alice]]></nickname></member></memberlist></link><link name="remark" type="link_plain"><plain><![CDATA[已结算]]></plain></link></link_list></content_template></sysmsgtemplate></sysmsg>"#
        })
        .to_string();
        let raw_revoke = serde_json::json!({
            "content": r#"<sysmsg type="revokemsgcontent"><revokemsgcontent><link><isRead>1</isRead><scene>revokemsgcontent</scene><stringContent>&quot;Alice&quot; 撤回了一条消息</stringContent></link><text>&quot;Alice&quot; 撤回了一条消息</text></revokemsgcontent></sysmsg>"#
        })
        .to_string();
        let raw_hongbao = serde_json::json!({
            "content": r#"<img src="SystemMessages_HongbaoIcon.png"/> 你领取了$wxid_alice01$的<_wc_custom_link_ href="weixin://hb">红包</_wc_custom_link_>"#
        })
        .to_string();

        // Insert directly with old broken texts to simulate pre-fix archive rows
        db.conn().execute(
            "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
             VALUES ('m1', '100@chatroom', '100@chatroom', 10002, 0, 1000, 1, 0, 0, '\"$username$\"修改群名为“$remark$” wxid_alice01 Alice 已结算', ?1, 1000)",
            [&raw_tmpl],
        )?;
        db.conn().execute(
            "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
             VALUES ('m2', '100@chatroom', '100@chatroom', 10002, 0, 1001, 2, 0, 0, '1revokemsgcontent\"Alice\" 撤回了一条消息\"Alice\" 撤回了一条消息', ?1, 1001)",
            [&raw_revoke],
        )?;
        db.conn().execute(
            "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
             VALUES ('m3', '100@chatroom', '100@chatroom', 10000, 0, 1002, 3, 0, 0, '你领取了$wxid_alice01$的红包', ?1, 1002)",
            [&raw_hongbao],
        )?;

        let updated = db.reparse_existing_messages_scoped(ReparseScope::OnlySystem)?;
        assert_eq!(updated, 3);

        let t1: String = db
            .conn()
            .query_row("SELECT text FROM messages WHERE msg_key = 'm1'", [], |r| r.get(0))?;
        let t2: String = db
            .conn()
            .query_row("SELECT text FROM messages WHERE msg_key = 'm2'", [], |r| r.get(0))?;
        let t3: String = db
            .conn()
            .query_row("SELECT text FROM messages WHERE msg_key = 'm3'", [], |r| r.get(0))?;
        assert_eq!(t1, "\"Alice\"修改群名为“已结算”");
        assert_eq!(t2, "\"Alice\" 撤回了一条消息");
        assert_eq!(t3, "你领取了Alice的红包");
        Ok(())
    }

    #[test]
    fn cross_shard_source_key_collision_never_overwrites_or_poisons_ingest() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        // 1. Insert shard-0 message with colliding legacy source_key.
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:roomA:100001".into(),
            source_key: Some("b1:roomA:1".into()),
            room_id: "roomA".into(),
            sender: "alice".into(),
            server_id: Some(100001),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_001,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "shard 0 original message".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{\"v\":1}".into(),
            attachments: vec![],
        })])?;

        // 2. Insert a DIFFERENT server message that collides on the same source_key:
        //    must NOT overwrite 100001 and must NOT fail UNIQUE(source_key).
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:roomA:200001".into(),
            source_key: Some("b1:roomA:1".into()),
            room_id: "roomA".into(),
            sender: "bob".into(),
            server_id: Some(200001),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_002,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "shard 1 distinct message".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{\"v\":2}".into(),
            attachments: vec![],
        })])?;

        // 3. Re-ingesting 200001 (which already exists by msg_key) with the colliding source_key
        //    must ALSO succeed without triggering UNIQUE poison-pill.
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:roomA:200001".into(),
            source_key: Some("b1:roomA:1".into()),
            room_id: "roomA".into(),
            sender: "bob".into(),
            server_id: Some(200001),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_002,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "shard 1 distinct message".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{\"v\":2}".into(),
            attachments: vec![],
        })])?;

        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        assert_eq!(count, 2, "both distinct server messages must survive");
        let t1: String = db.conn().query_row(
            "SELECT text FROM messages WHERE msg_key = 'srv:roomA:100001'",
            [],
            |r| r.get(0),
        )?;
        let t2: String = db.conn().query_row(
            "SELECT text FROM messages WHERE msg_key = 'srv:roomA:200001'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(t1, "shard 0 original message");
        assert_eq!(t2, "shard 1 distinct message");
        Ok(())
    }

    #[test]
    fn moment_rescan_preserves_archived_media_blob_sha256() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        let sha1 = objects::sha256_bytes(b"moment-img-1");
        let sha2 = objects::sha256_bytes(b"moment-vid-2");
        let initial_media = serde_json::json!([
            {
                "kind": "image",
                "md5": "abc123",
                "url": "https://example.invalid/1.jpg",
                "blob_sha256": sha1
            },
            {
                "kind": "video",
                "md5": "def456",
                "url": "https://example.invalid/2.mp4",
                "blob_sha256": sha2
            }
        ])
        .to_string();

        db.ingest_batch(&[IngestRecord::Moment(MomentInput {
            tid: "sns_1".into(),
            author: "alice".into(),
            posted_ts: 1_700_000_100,
            text: "hello moments".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: Some(initial_media),
            likes_json: None,
            comments_json: None,
            raw_xml: "<xml/>".into(),
        })])?;

        let before = db.conn().total_changes();
        // Later rescan after WeChat evicted local cache/*/Sns/: blob_sha256 is absent/null.
        let evicted_media = serde_json::json!([
            {
                "kind": "image",
                "md5": "abc123",
                "url": "https://example.invalid/1.jpg"
            },
            {
                "kind": "video",
                "md5": "def456",
                "url": "https://example.invalid/2.mp4"
            }
        ])
        .to_string();

        db.ingest_batch(&[IngestRecord::Moment(MomentInput {
            tid: "sns_1".into(),
            author: "alice".into(),
            posted_ts: 1_700_000_100,
            text: "hello moments".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: Some(evicted_media),
            likes_json: Some("[{\"username\":\"bob\",\"nickname\":\"Bob\"}]".into()),
            comments_json: None,
            raw_xml: "<xml/>".into(),
        })])?;

        assert_eq!(
            db.conn().total_changes() - before,
            1,
            "likes must not rewrite FTS"
        );
        let saved_media: String = db.conn().query_row(
            "SELECT media_json FROM moments WHERE tid = 'sns_1'",
            [],
            |r| r.get(0),
        )?;
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&saved_media)?;
        assert_eq!(parsed[0]["blob_sha256"], sha1);
        assert_eq!(parsed[1]["blob_sha256"], sha2);
        Ok(())
    }

    #[test]
    fn enrichment_metadata_does_not_enqueue_search() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "personal")?;
        db.conn().execute_batch(
            "INSERT INTO messages (id, msg_key, room_id, sender, msg_type, sent_ts,
                                   sort_seq, raw_json, updated_ms)
             VALUES (1, 'sample', 'room', 'sender', 34, 1, 1, '', 1);
             INSERT INTO blobs (sha256, bytes, transcript_text, first_seen_ms)
             VALUES ('blob', 1, 'original', 1);
             INSERT INTO message_attachments (message_id, slot, role, blob_sha256)
             VALUES (1, 'voice', 'voice', 'blob'), (1, 'copy', 'voice', 'blob');",
        )?;
        let segments = r#"[{"text":"original","start_ms":200}]"#;
        let before = db.conn().total_changes();
        assert_eq!(
            db.update_blob_enrichment("blob", None, Some("original"), Some(segments), Some("model"))?,
            0
        );
        assert_eq!(db.conn().total_changes() - before, 1);
        let message = db.get_message_by_id(1)?.unwrap();
        assert_eq!(
            message.attachments[0].transcript_segments_json.as_deref(),
            Some(segments)
        );
        assert_eq!(message.attachments[0].enrich_model.as_deref(), Some("model"));
        assert!(!crate::search::has_pending_messages(&db)?);
        assert_eq!(
            db.update_blob_enrichment("blob", None, Some("revised"), None, None)?,
            1
        );
        assert_eq!(
            db.update_blob_enrichment("blob", Some("caption"), None, None, None)?,
            0
        );
        assert_eq!(crate::search::sync_dirty(&db)?, 1);
        let response = crate::search::search_messages(
            &db,
            &crate::search::MessageSearchQuery {
                text: "revised".into(),
                ..Default::default()
            },
        )?;
        assert_eq!(response.total, 1);
        Ok(())
    }

    #[test]
    fn moment_media_sync_changes_only_affected_slots() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "personal")?;
        db.conn().execute(
            "INSERT INTO moments (id, tid, author, posted_ts, raw_xml, updated_ms)
             VALUES (1, 'moment', 'sender', 1, '', 1)",
            [],
        )?;
        let (a, b, c) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        let tx = db.conn.transaction()?;
        for sha in [&a, &b, &c] {
            tx.execute("INSERT INTO blobs (sha256, bytes, first_seen_ms) VALUES (?1, 0, 1)", [sha])?;
        }
        let initial = serde_json::json!([
            {"blob_sha256": a, "url": "old"}, {"blob_sha256": b}, {"blob_sha256": c}
        ]).to_string();
        sync_moment_media_tx(&tx, 1, Some(&initial))?;
        let before = tx.total_changes();
        let changed = serde_json::json!([
            {"blob_sha256": a, "url": "new"}, {"blob_sha256": c}
        ]).to_string();
        sync_moment_media_tx(&tx, 1, Some(&changed))?;
        assert_eq!(tx.total_changes() - before, 2);
        assert_eq!(blob_ref_count_tx(&tx, &a)?, 1);
        assert_eq!(blob_ref_count_tx(&tx, &b)?, 0);
        assert_eq!(blob_ref_count_tx(&tx, &c)?, 1);
        sync_moment_media_tx(&tx, 1, Some(&changed))?;
        assert_eq!(tx.total_changes() - before, 2);
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn attachment_display_metadata_does_not_enqueue_search() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        let mut message = MessageInput {
            msg_key: "srv:room:1".into(),
            source_key: None,
            room_id: "room".into(),
            sender: "alice".into(),
            server_id: Some(1),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "image".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "none".into(),
                blob_sha256: None,
                thumb_sha256: None,
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
                bytes: None,
                mime: None,
            }],
        };
        db.ingest_batch(&[IngestRecord::Message(message.clone())])?;
        db.conn().execute_batch(
            "CREATE TEMP TABLE blob_reference_updates (message_id INTEGER);
             CREATE TEMP TRIGGER record_blob_reference_update
             AFTER UPDATE OF blob_sha256, thumb_sha256 ON message_attachments BEGIN
                 INSERT INTO blob_reference_updates VALUES (NEW.message_id);
             END;",
        )?;
        message.attachments[0].width = Some(120);
        db.ingest_batch(&[IngestRecord::Message(message.clone())])?;
        assert_eq!(
            db.get_message_by_id(1)?.unwrap().attachments[0].width,
            Some(120)
        );
        let count = |db: &ArchiveDb| {
            db.conn()
                .query_row("SELECT count(*) FROM index_dirty", [], |r| {
                    r.get::<_, i64>(0)
                })
        };
        assert_eq!(count(&db)?, 0);
        message.attachments[0].filename = Some("indexable.jpg".into());
        db.ingest_batch(&[IngestRecord::Message(message.clone())])?;
        assert_eq!(count(&db)?, 1);
        let reference_updates = |db: &ArchiveDb| {
            db.conn().query_row("SELECT count(*) FROM blob_reference_updates", [], |r| {
                r.get::<_, i64>(0)
            })
        };
        assert_eq!(reference_updates(&db)?, 0);
        let digest = "a".repeat(64);
        message.attachments[0].blob_sha256 = Some(digest.clone());
        message.attachments[0].quality = "original".into();
        db.ingest_batch(&[IngestRecord::Message(message)])?;
        assert_eq!(reference_updates(&db)?, 1);
        let row = db.get_message_by_id(1)?.unwrap();
        assert_eq!(row.attachments[0].blob_sha256.as_deref(), Some(digest.as_str()));
        assert_eq!(row.attachments[0].quality, "original");
        Ok(())
    }

    #[test]
    fn message_updates_only_touch_changed_columns() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        let mut message: MessageInput = serde_json::from_value(serde_json::json!({
            "msg_key": "loc:room:1", "source_key": "source:1",
            "room_id": "room", "sender": "alice", "msg_type": 1,
            "sent_ts": 1, "sort_seq": 1, "text": "initial", "raw_json": "{}"
        }))?;
        db.ingest_batch(&[IngestRecord::Message(message.clone())])?;
        db.conn().execute_batch(
            "CREATE TEMP TABLE updated_columns (name TEXT);
             CREATE TEMP TRIGGER touch_identity AFTER UPDATE OF msg_key ON messages BEGIN
                 INSERT INTO updated_columns VALUES ('key');
             END;
             CREATE TEMP TRIGGER touch_placement AFTER UPDATE OF sender, sent_ts, sort_seq, source_key ON messages BEGIN
                 INSERT INTO updated_columns VALUES ('placement');
             END;
             CREATE TEMP TRIGGER touch_text AFTER UPDATE OF text ON messages BEGIN
                 INSERT INTO updated_columns VALUES ('text');
             END;",
        )?;
        message.text = "corrected".into();
        let corrected = IngestRecord::Message(message.clone());
        db.ingest_batch(std::slice::from_ref(&corrected))?;
        db.ingest_batch(std::slice::from_ref(&corrected))?;
        message.msg_key = "srv:room:10".into();
        message.server_id = Some(10);
        db.ingest_batch(&[IngestRecord::Message(message)])?;
        let row = db.get_message_by_id(1)?.unwrap();
        assert_eq!(
            (row.msg_key.as_str(), row.server_id, row.text.as_str()),
            ("srv:room:10", Some(10), "corrected")
        );
        let mut stmt = db
            .conn()
            .prepare("SELECT name FROM updated_columns ORDER BY rowid")?;
        let touched = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(touched, ["text", "key"]);
        Ok(())
    }

    #[test]
    fn article_assets_append_without_replacing_existing_references() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        db.conn().execute_batch(
            "INSERT INTO articles (canonical_key, publisher_id, canonical_url, capture_state, updated_ms)
             VALUES ('article', 'publisher', 'https://example.invalid/a', 'partial', 1);
             INSERT INTO blobs (sha256, bytes, first_seen_ms) VALUES ('old', 0, 1), ('new', 0, 1);",
        )?;
        let tx = db.conn.transaction()?;
        let old = BTreeMap::from([("image-a".into(), "old".into())]);
        assert!(insert_article_assets_tx(&tx, 1, &old)?);
        let before = tx.total_changes();
        let next = BTreeMap::from([
            ("image-a".into(), "new".into()),
            ("image-b".into(), "new".into()),
        ]);
        assert!(insert_article_assets_tx(&tx, 1, &next)?);
        assert_eq!(tx.total_changes() - before, 1);
        assert_eq!(load_article_assets_tx(&tx, 1)?["image-a"], "old");
        assert!(!insert_article_assets_tx(&tx, 1, &next)?);
        assert_eq!(tx.total_changes() - before, 1);
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn annotations_write_only_changed_tag_rows() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        db.conn().execute(
            "INSERT INTO moments (tid, author, posted_ts, raw_xml, updated_ms)
             VALUES ('moment', 'alice', 1, '', 1)",
            [],
        )?;
        let id = db.conn().last_insert_rowid();
        db.set_annotation("moment", id, None, Some(&["old".into(), "keep".into()]))?;
        let before = db.conn().total_changes();
        db.set_annotation(
            "moment",
            id,
            None,
            Some(&["keep".into(), " old ".into(), "keep".into()]),
        )?;
        assert_eq!(db.conn().total_changes(), before);
        db.conn().execute_batch(
            "CREATE TEMP TABLE tag_writes (op TEXT, tag TEXT);
             CREATE TEMP TRIGGER tag_insert AFTER INSERT ON entity_tags BEGIN
                 INSERT INTO tag_writes VALUES ('insert', NEW.tag);
             END;
             CREATE TEMP TRIGGER tag_delete AFTER DELETE ON entity_tags BEGIN
                 INSERT INTO tag_writes VALUES ('delete', OLD.tag);
             END;",
        )?;
        db.set_annotation("moment", id, None, Some(&["new".into(), "keep".into()]))?;
        let mut stmt = db.conn().prepare("SELECT op, tag FROM tag_writes ORDER BY op")?;
        let changes = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            changes,
            [("delete".into(), "old".into()), ("insert".into(), "new".into())]
        );
        Ok(())
    }

    #[test]
    fn v11_upgrade_reads_normalized_tags_without_rewriting_legacy_rows() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = ArchiveDb::init(tmp.path(), "personal")?;
        for table in ["messages", "articles", "moments"] {
            let obsolete_columns: i64 = db.conn().query_row(
                "SELECT count(*) FROM pragma_table_info(?1) WHERE name = 'tags_json'",
                [table],
                |r| r.get(0),
            )?;
            assert_eq!(obsolete_columns, 0);
        }
        db.conn().execute_batch(
            "ALTER TABLE messages ADD COLUMN tags_json TEXT;
             ALTER TABLE articles ADD COLUMN tags_json TEXT;
             ALTER TABLE moments ADD COLUMN tags_json TEXT;
             INSERT INTO messages (msg_key, room_id, sender, sent_ts, sort_seq, msg_type, raw_json, updated_ms, tags_json)
             VALUES ('loc:test', 'room', 'alice', 1, 1, 1, '', 1, '[\"staletag\"]');
             INSERT INTO articles (canonical_key, publisher_id, canonical_url, capture_state, updated_ms)
             VALUES ('article', 'publisher', 'https://example.invalid/a', 'partial', 1);
             INSERT INTO moments (tid, author, posted_ts, raw_xml, updated_ms)
             VALUES ('moment', 'alice', 1, '', 1);
             INSERT INTO entity_tags VALUES ('message', 1, 'realtag');
             DROP TABLE emoticon_fetch_state;
             PRAGMA user_version = 11;",
        )?;
        drop(db);

        let mut db = ArchiveDb::open(tmp.path())?;
        let (old_tags, updated): (String, i64) = db.conn().query_row(
            "SELECT tags_json, updated_ms FROM messages WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!((old_tags.as_str(), updated), ("[\"staletag\"]", 1));
        assert_eq!(
            db.room_messages("room", None, 10)?[0].tags_json.as_deref(),
            Some("[\"realtag\"]")
        );

        db.set_annotation("article", 1, None, Some(&["articletag".into()]))?;
        db.set_annotation("moment", 1, None, Some(&["momenttag".into()]))?;
        let article = crate::search::ArticleSearchQuery {
            text: "articletag".into(),
            ..Default::default()
        };
        let moment = crate::search::MomentSearchQuery {
            text: "momenttag".into(),
            ..Default::default()
        };
        assert_eq!(crate::search::search_articles(&db, &article)?.total, 1);
        assert_eq!(
            crate::search::search_moments_query(&db, &moment)?.hits[0]
                .tags_json
                .as_deref(),
            Some("[\"momenttag\"]")
        );

        let mut message = crate::search::MessageSearchQuery {
            text: "realtag".into(),
            ..Default::default()
        };
        crate::search::rebuild(&db)?;
        assert_eq!(crate::search::search_messages(&db, &message)?.total, 1);
        db.set_annotation("message", 1, None, Some(&[]))?;
        crate::search::sync_dirty(&db)?;
        assert!(db.get_message_by_id(1)?.unwrap().tags_json.is_none());
        assert_eq!(crate::search::search_messages(&db, &message)?.total, 0);
        db.set_annotation("message", 1, None, Some(&["updatedtag".into()]))?;
        crate::search::sync_dirty(&db)?;
        message.text = "updatedtag".into();
        assert_eq!(crate::search::search_messages(&db, &message)?.total, 1);
        Ok(())
    }

    #[test]
    fn v11_upgrade_preserves_state_and_rejects_pre_v11_archives() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = ArchiveDb::init(tmp.path(), "personal")?;
        db.conn().execute_batch(
            "DROP TABLE emoticon_fetch_state;
             DROP INDEX idx_att_blob;
             CREATE INDEX idx_att_blob ON message_attachments (blob_sha256) WHERE blob_sha256 IS NOT NULL;
             CREATE INDEX idx_att_image_blob ON message_attachments (blob_sha256) WHERE role = 'image' AND blob_sha256 IS NOT NULL;
             PRAGMA user_version = 11;
             INSERT INTO messages (id, msg_key, room_id, sender, sent_ts, sort_seq, msg_type, text, raw_json, updated_ms)
             VALUES (2, 'loc:test', 'room', 'alice', 1, 1, 1, 'pending append', '', 1);
             INSERT INTO index_append VALUES (1, 2);
             INSERT INTO index_dirty VALUES ('message', 1, 'delete');",
        )?;
        drop(db);

        let db = ArchiveDb::open(tmp.path())?;
        let ver: i64 = db
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        assert_eq!(ver, EXTENSIONS_VERSION);
        assert_eq!(db.get_message_by_id(2)?.unwrap().text, "pending append");
        let (first_append, pending_delete, has_em_state, has_old_idx): (i64, String, bool, bool) =
            db.conn().query_row(
                "SELECT (SELECT first_id FROM index_append),
                        (SELECT op FROM index_dirty WHERE entity_kind = 'message' AND entity_id = 1),
                        EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'emoticon_fetch_state'),
                        EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_att_image_blob')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
        assert_eq!((first_append, pending_delete.as_str()), (2, "delete"));
        assert!(has_em_state);
        assert!(!has_old_idx);

        // Archives older than v11 fail closed with an explicit schema error.
        db.conn().pragma_update(None, "user_version", 10)?;
        drop(db);
        let err = ArchiveDb::open(tmp.path())
            .err()
            .expect("pre-v11 archive must be rejected");
        assert!(
            err.to_string().contains("minimum supported v11"),
            "unexpected error: {err:#}"
        );
        Ok(())
    }

    #[test]
    fn identical_reingest_is_zero_write_and_enqueues_no_dirty_index_rows() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        let batch = vec![
            IngestRecord::Contact(ContactInput {
                handle: "wxid_bob".into(),
                kind: "person".into(),
                nickname: Some("Bob".into()),
                ..Default::default()
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:wxid_bob:42".into(),
                source_key: Some("b1:message_0.db:wxid_bob:1".into()),
                room_id: "wxid_bob".into(),
                sender: "wxid_bob".into(),
                server_id: Some(42),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1_700_000_050,
                sort_seq: 100,
                outgoing: false,
                recalled: false,
                text: "unchanged hello".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{\"k\":1}".into(),
                attachments: vec![],
            }),
            IngestRecord::Moment(MomentInput {
                tid: "sns_same".into(),
                author: "wxid_bob".into(),
                posted_ts: 1_700_000_060,
                text: "same moment".into(),
                location: None,
                link_title: None,
                link_url: None,
                media_json: None,
                likes_json: None,
                comments_json: None,
                raw_xml: "<m/>".into(),
            }),
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:1:2:1".into(),
                publisher_id: "gh_pub".into(),
                publisher_name: Some("Pub".into()),
                title: Some("Title".into()),
                author: None,
                published_ts: Some(1_700_000_070),
                canonical_url: "https://mp.weixin.qq.com/s/test".into(),
                capture_state: "pending".into(),
                html_sha256: None,
                body_text: String::new(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: None,
                ref_item_index: 0,
            }),
        ];

        db.ingest_batch(&batch)?;
        // Drain index_dirty to simulate completed search sync.
        db.conn().execute("DELETE FROM index_dirty", [])?;

        let changes_before = db.conn().total_changes();
        let state_before = db.load_local_state()?;

        // Re-ingest the exact same batch: must execute 0 SQLite row mutations and 0 dirty enqueues.
        db.ingest_batch(&batch)?;
        assert_eq!(
            db.conn().total_changes(),
            changes_before,
            "identical re-ingest must perform zero SQLite row writes"
        );
        let dirty_count: i64 =
            db.conn()
                .query_row("SELECT COUNT(*) FROM index_dirty", [], |r| r.get(0))?;
        assert_eq!(dirty_count, 0, "identical re-ingest must not enqueue index_dirty");
        assert_eq!(
            db.load_local_state()?.last_ingest_ms,
            state_before.last_ingest_ms,
            "no-op ingest must not rewrite local_state.json"
        );
        Ok(())
    }

    #[test]
    fn article_before_message_in_same_batch_resolves_article_refs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        db.ingest_batch(&[
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:biz:99:1".into(),
                publisher_id: "gh_pub".into(),
                publisher_name: Some("Pub".into()),
                title: Some("Article First".into()),
                author: None,
                published_ts: Some(1_700_000_070),
                canonical_url: "https://mp.weixin.qq.com/s/first".into(),
                capture_state: "pending".into(),
                html_sha256: None,
                body_text: String::new(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: Some("srv:gh_pub:777".into()),
                ref_item_index: 0,
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:gh_pub:777".into(),
                source_key: Some("b1:biz_message_0.db:gh_pub:1".into()),
                room_id: "gh_pub".into(),
                sender: "gh_pub".into(),
                server_id: Some(777),
                msg_type: 49,
                sub_type: 0,
                sent_ts: 1_700_000_070,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "Article First".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
        ])?;

        let refs: i64 =
            db.conn()
                .query_row("SELECT COUNT(*) FROM article_refs", [], |r| r.get(0))?;
        assert_eq!(
            refs, 1,
            "deferred article_refs must link article to message in same batch"
        );
        Ok(())
    }

    #[test]
    fn synthesizes_unnamed_group_and_system_box_titles_and_repairs_malformed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        db.ingest_batch(&[
            IngestRecord::Contact(ContactInput {
                handle: "wxid_a".into(),
                kind: "person".into(),
                nickname: Some("Alice".into()),
                ..Default::default()
            }),
            IngestRecord::Contact(ContactInput {
                handle: "wxid_b".into(),
                kind: "person".into(),
                nickname: Some("Bob".into()),
                ..Default::default()
            }),
            IngestRecord::RoomMembers(RoomMembersInput {
                room_id: "555@chatroom".into(),
                members: vec![
                    ("wxid_a".into(), Some("Alice".into())),
                    ("wxid_b".into(), Some("Bob".into())),
                ],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m_grp".into(),
                source_key: None,
                room_id: "555@chatroom".into(),
                sender: "wxid_a".into(),
                server_id: Some(1),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "hi".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m_box".into(),
                source_key: None,
                room_id: "brandservicebox@hardcode".into(),
                sender: "brandservicebox@hardcode".into(),
                server_id: Some(2),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1001,
                sort_seq: 2,
                outgoing: false,
                recalled: false,
                text: "notice".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
        ])?;

        let (_, rooms) = db.list_rooms_page(None, false, 0, 20)?;
        let grp = rooms.iter().find(|r| r.room_id == "555@chatroom").unwrap();
        assert_eq!(grp.title, "Alice、Bob");
        assert_eq!(grp.kind, "group");
        let box_room = rooms
            .iter()
            .find(|r| r.room_id == "brandservicebox@hardcode")
            .unwrap();
        assert_eq!(box_room.title, "服务号");
        assert_eq!(box_room.kind, "service");

        // Malformed HTML link message repaired by ReparseScope::OnlyMalformed
        let raw_link = serde_json::json!({
            "content": r#"<msg><appmsg><title>通知</title><des><![CDATA[<a href="https://example.com">查看详情</a>]]></des><type>5</type></appmsg></msg>"#
        })
        .to_string();
        db.conn().execute(
            "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
             VALUES ('m_mal', '555@chatroom', 'wxid_a', 49, 5, 1002, 3, 0, 0, '[链接] 通知 — <a href=\"https://example.com\">查看详情</a>', ?1, 1002)",
            [&raw_link],
        )?;
        let reparsed = db.reparse_existing_messages_scoped(ReparseScope::OnlyMalformed)?;
        assert_eq!(reparsed, 1);
        let cleaned: String = db
            .conn()
            .query_row("SELECT text FROM messages WHERE msg_key = 'm_mal'", [], |r| r.get(0))?;
        assert_eq!(cleaned, "[链接] 通知 — 查看详情");
        Ok(())
    }

    #[test]
    fn media_upgrade_shell_before_main_message_backfills_sent_ts_and_room_stats() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        // 1. Out-of-order MediaUpgrade arrives first with sent_ts = 0, sort_seq = 0.
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:room_m2:555".into(),
            source_key: Some("b1:message_0.db:room_m2:10".into()),
            room_id: "room_m2".into(),
            sender: String::new(),
            server_id: Some(555),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 0,
            sort_seq: 0,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        })])?;

        // 2. Real message arrives afterwards -> must backfill sent_ts, sort_seq, and room_stats.last_ts.
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:room_m2:555".into(),
            source_key: Some("b1:message_0.db:room_m2:10".into()),
            room_id: "room_m2".into(),
            sender: "alice".into(),
            server_id: Some(555),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_750_000_000,
            sort_seq: 1_750_000_000_001,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{\"ok\":true}".into(),
            attachments: vec![],
        })])?;

        let (ts, seq): (i64, i64) = db.conn().query_row(
            "SELECT sent_ts, sort_seq FROM messages WHERE msg_key = 'srv:room_m2:555'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(ts, 1_750_000_000);
        assert_eq!(seq, 1_750_000_000_001);
        let last_ts: i64 = db.conn().query_row(
            "SELECT last_ts FROM room_stats WHERE room_id = 'room_m2'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(last_ts, 1_750_000_000);
        Ok(())
    }

    #[test]
    fn contact_profile_uses_sender_ts_index_and_room_search_candidates_hydrate_subset() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        db.ingest_batch(&[
            IngestRecord::Contact(ContactInput {
                handle: "wxid_alice".into(),
                kind: "person".into(),
                nickname: Some("Alice".into()),
                ..Default::default()
            }),
            IngestRecord::Contact(ContactInput {
                handle: "100@chatroom".into(),
                kind: "group".into(),
                nickname: Some("Alpha Group".into()),
                ..Default::default()
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "dm1".into(),
                source_key: None,
                room_id: "wxid_alice".into(),
                sender: "wxid_me".into(),
                server_id: Some(1),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1000,
                sort_seq: 1,
                outgoing: true,
                recalled: false,
                text: "hello dm".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "grp1".into(),
                source_key: None,
                room_id: "100@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: Some(2),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 2500,
                sort_seq: 2,
                outgoing: false,
                recalled: false,
                text: "hello group".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
        ])?;

        // 1. Verify idx_messages_sender_ts is used as covering index for sender MIN/MAX lookups
        let plan: String = db.conn().query_row(
            "EXPLAIN QUERY PLAN SELECT MIN(sent_ts) FROM messages WHERE sender = 'wxid_alice'",
            [],
            |r| r.get(3),
        )?;
        assert!(
            plan.contains("idx_messages_sender_ts"),
            "expected idx_messages_sender_ts covering seek, got: {plan}"
        );

        // 2. Verify contact_profile merges DM (room_id=wxid_alice, ts=1000) and group (sender=wxid_alice, ts=2500)
        let prof = db.contact_profile("wxid_alice")?.expect("profile exists");
        assert_eq!(prof.dm_room_id.as_deref(), Some("wxid_alice"));
        assert_eq!(prof.first_ts, Some(1000));
        assert_eq!(prof.last_ts, Some(2500));

        // 3. Verify two-phase room search candidates + targeted hydration
        let cands = db.list_room_search_candidates(Some("group"), false)?;
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].room_id, "100@chatroom");
        assert_eq!(cands[0].title, "Alpha Group");

        let hydrated = db.load_room_summaries_by_ids(&["100@chatroom".to_string()])?;
        let sum = hydrated.get("100@chatroom").expect("hydrated summary");
        assert_eq!(sum.last_preview.as_deref(), Some("hello group"));
        assert_eq!(sum.first_ts, Some(2500));
        Ok(())
    }

    #[test]
    fn list_room_media_filters_by_sender_and_paginates_without_gaps() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        let mk_img = |slot: &str, name: &str| AttachmentInput {
            slot: slot.into(),
            role: "image".into(),
            quality: "none".into(),
            blob_sha256: None,
            thumb_sha256: None,
            bytes: None,
            mime: Some("image/jpeg".into()),
            filename: Some(name.into()),
            duration_ms: None,
            width: None,
            height: None,
        };

        db.ingest_batch(&[
            IngestRecord::Contact(ContactInput {
                handle: "wxid_alice".into(),
                kind: "person".into(),
                nickname: Some("Alice".into()),
                ..Default::default()
            }),
            IngestRecord::Contact(ContactInput {
                handle: "200@chatroom".into(),
                kind: "group".into(),
                nickname: Some("Media Room".into()),
                ..Default::default()
            }),
            IngestRecord::RoomMembers(RoomMembersInput {
                room_id: "200@chatroom".into(),
                members: vec![
                    ("wxid_alice".into(), Some("AliceAlias".into())),
                    ("wxid_bob".into(), Some("BobInGroup".into())),
                ],
            }),
            // Equal sent_ts=2000 with different sort_seq to verify cursor stability
            IngestRecord::Message(MessageInput {
                msg_key: "m1".into(),
                source_key: None,
                room_id: "200@chatroom".into(),
                sender: "wxid_me".into(),
                server_id: Some(1),
                msg_type: 3,
                sub_type: 0,
                sent_ts: 2000,
                sort_seq: 10,
                outgoing: true,
                recalled: false,
                text: "[图片]".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![mk_img("img1", "me_1.jpg"), mk_img("img2", "me_2.jpg")],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m2".into(),
                source_key: None,
                room_id: "200@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: Some(2),
                msg_type: 3,
                sub_type: 0,
                sent_ts: 2000,
                sort_seq: 5,
                outgoing: false,
                recalled: false,
                text: "[图片]".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![mk_img("img1", "alice_1.jpg")],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m3".into(),
                source_key: None,
                room_id: "200@chatroom".into(),
                sender: "wxid_bob".into(),
                server_id: Some(3),
                msg_type: 3,
                sub_type: 0,
                sent_ts: 1500,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[图片]".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![mk_img("img1", "bob_1.jpg")],
            }),
            // Link messages from self and Alice
            IngestRecord::Message(MessageInput {
                msg_key: "l1".into(),
                source_key: None,
                room_id: "200@chatroom".into(),
                sender: "wxid_me".into(),
                server_id: Some(4),
                msg_type: 49,
                sub_type: 5,
                sent_ts: 3000,
                sort_seq: 2,
                outgoing: true,
                recalled: false,
                text: "[链接] Self Link".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "l2".into(),
                source_key: None,
                room_id: "200@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: Some(5),
                msg_type: 49,
                sub_type: 5,
                sent_ts: 3000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[链接] Alice Link".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
        ])?;

        // 1. Page through all 4 images with limit=1 (covers equal sent_ts and multi-slot message)
        let mut collected = Vec::new();
        let mut cursor: Option<String> = None;
        let mut page_idx = 0;
        loop {
            let page =
                db.list_room_media("200@chatroom", "image", cursor.as_deref(), 1, None, true)?;
            if page_idx == 0 {
                assert_eq!(page.total, Some(4));
            } else {
                assert_eq!(
                    page.total, None,
                    "paginated cursor requests skip COUNT(*)"
                );
            }
            for it in page.items {
                collected.push(it.filename.unwrap());
            }
            page_idx += 1;
            if page.next_cursor.is_none() {
                break;
            }
            cursor = page.next_cursor;
            assert!(page_idx <= 5, "cursor loop must terminate");
        }
        assert_eq!(
            collected,
            vec!["me_2.jpg", "me_1.jpg", "alice_1.jpg", "bob_1.jpg"]
        );

        // 1b. include_total=false skips COUNT(*) when has_more is true, returns exact len when !has_more
        let fast_p1 = db.list_room_media("200@chatroom", "image", None, 1, None, false)?;
        assert_eq!(fast_p1.total, None);
        assert!(fast_p1.next_cursor.is_some());

        // 1c. Separate senders aggregation endpoint returns room_nickname and exact counts
        let img_senders = db.list_room_media_senders("200@chatroom", "image")?;
        assert_eq!(img_senders.total, 4);
        assert_eq!(img_senders.senders.len(), 3);
        assert_eq!(img_senders.senders[0].handle, "wxid_me");
        assert!(img_senders.senders[0].is_self);
        assert_eq!(img_senders.senders[0].count, 2);
        let alice = img_senders
            .senders
            .iter()
            .find(|s| s.handle == "wxid_alice")
            .expect("alice sender");
        assert_eq!(alice.display_name, "Alice");
        assert_eq!(alice.room_nickname.as_deref(), Some("AliceAlias"));
        let bob = img_senders
            .senders
            .iter()
            .find(|s| s.handle == "wxid_bob")
            .expect("bob sender");
        assert_eq!(bob.display_name, "BobInGroup");
        assert_eq!(bob.room_nickname.as_deref(), Some("BobInGroup"));
        assert_eq!(bob.count, 1);
        assert_eq!(img_senders.filtered_total(Some("self")), 2);
        assert_eq!(img_senders.filtered_total(Some("other")), 2);
        assert_eq!(img_senders.filtered_total(Some("wxid_bob")), 1);

        // 2. Filter images by self, other, and specific handle
        let self_page =
            db.list_room_media("200@chatroom", "image", None, 10, Some("self"), false)?;
        assert_eq!(self_page.total, Some(2));
        assert!(self_page.items.iter().all(|it| it.outgoing));

        let other_page =
            db.list_room_media("200@chatroom", "image", None, 10, Some("other"), false)?;
        assert_eq!(other_page.total, Some(2));
        assert!(other_page.items.iter().all(|it| !it.outgoing));

        let bob_page =
            db.list_room_media("200@chatroom", "image", None, 10, Some("wxid_bob"), false)?;
        assert_eq!(bob_page.total, Some(1));
        assert_eq!(bob_page.items[0].filename.as_deref(), Some("bob_1.jpg"));
        assert_eq!(bob_page.items[0].sender_name, "BobInGroup");

        // 3. Links: filter, paginate, and verify covering index + article_refs index usage
        let l_p1 = db.list_room_media("200@chatroom", "link", None, 1, None, true)?;
        assert_eq!(l_p1.total, Some(2));
        assert_eq!(l_p1.items[0].link_title.as_deref(), Some("[链接] Self Link"));
        let l_p2 = db.list_room_media(
            "200@chatroom",
            "link",
            l_p1.next_cursor.as_deref(),
            1,
            None,
            true,
        )?;
        assert_eq!(l_p2.total, None);
        assert_eq!(l_p2.items.len(), 1);
        assert_eq!(l_p2.items[0].link_title.as_deref(), Some("[链接] Alice Link"));
        assert!(l_p2.next_cursor.is_none());

        let l_alice =
            db.list_room_media("200@chatroom", "link", None, 10, Some("wxid_alice"), false)?;
        assert_eq!(l_alice.total, Some(1));
        assert_eq!(l_alice.items[0].sender, "wxid_alice");

        let link_senders = db.list_room_media_senders("200@chatroom", "link")?;
        assert_eq!(link_senders.total, 2);
        assert_eq!(link_senders.senders.len(), 2);

        // Even before ANALYZE, purged-blob sync lookups and room-link sender counts must hit their
        // partial indexes rather than full-scanning `blobs` or `messages`.
        let purged_plan: String = db.conn().query_row(
            "EXPLAIN QUERY PLAN SELECT sha256 FROM blobs WHERE status = 'purged' AND status != 'present'",
            [],
            |r| r.get(3),
        )?;
        assert!(
            purged_plan.contains("idx_blobs_non_present"),
            "expected idx_blobs_non_present without ANALYZE, got: {purged_plan}"
        );
        let link_sender_plan: String = db.conn().query_row(
            "EXPLAIN QUERY PLAN
             SELECT m.id, m.sender, m.outgoing
             FROM messages m INDEXED BY idx_messages_room_link
             WHERE m.room_id = '200@chatroom'
               AND m.msg_type = 49 AND m.sub_type IN (3, 4, 5, 24, 44, 53, 68, 92, 135)",
            [],
            |r| r.get(3),
        )?;
        assert!(
            link_sender_plan.contains("idx_messages_room_link"),
            "expected idx_messages_room_link without ANALYZE, got: {link_sender_plan}"
        );

        let explain_all = |sql: &str| -> Result<String> {
            let mut st = db.conn().prepare(sql)?;
            let mut rows = st.query([])?;
            let mut lines = Vec::new();
            while let Some(r) = rows.next()? {
                lines.push(r.get::<_, String>(3)?);
            }
            Ok(lines.join(" | "))
        };
        let tag_plan = explain_all(
            "EXPLAIN QUERY PLAN
             SELECT COUNT(*) FROM messages m
             WHERE m.id IN (SELECT et.entity_id FROM entity_tags et WHERE et.entity_kind = 'message' AND et.tag = 'vip')",
        )?;
        assert!(
            tag_plan.contains("idx_entity_tags_tag") && !tag_plan.contains("SCAN m"),
            "expected tag IN query to drive from idx_entity_tags_tag, got: {tag_plan}"
        );
        let chunker_plan = explain_all(
            "EXPLAIN QUERY PLAN
             SELECT id FROM messages
             WHERE room_id = '200@chatroom' AND (sent_ts, sort_seq, id) > (1000, 1000, 1)
             ORDER BY sent_ts ASC, sort_seq ASC, id ASC LIMIT 100",
        )?;
        assert!(
            chunker_plan.contains("idx_messages_timeline")
                && !chunker_plan.contains("TEMP B-TREE")
                && !chunker_plan.contains("MULTI-INDEX"),
            "expected row-value cursor seek on idx_messages_timeline, got: {chunker_plan}"
        );
        let art_browse_plan = explain_all(
            "EXPLAIN QUERY PLAN
             SELECT id FROM articles
             ORDER BY COALESCE(published_ts, updated_ms / 1000) DESC, id DESC LIMIT 40",
        )?;
        assert!(
            art_browse_plan.contains("idx_articles_sort_ts")
                && !art_browse_plan.contains("TEMP B-TREE"),
            "expected articles browse to use idx_articles_sort_ts without temp sort, got: {art_browse_plan}"
        );
        let art_facet_plan = explain_all(
            "EXPLAIN QUERY PLAN SELECT COALESCE(published_ts, updated_ms / 1000) FROM articles",
        )?;
        assert!(
            art_facet_plan.contains("COVERING INDEX idx_articles_sort_ts"),
            "expected articles month facets to use covering idx_articles_sort_ts, got: {art_facet_plan}"
        );
        let art_capture_plan = explain_all(
            "EXPLAIN QUERY PLAN
             SELECT a.id FROM articles a
             WHERE a.capture_state = 'pending' AND a.published_ts IS NOT NULL AND a.published_ts BETWEEN 1000 AND 2000
             ORDER BY a.published_ts DESC, a.id DESC LIMIT 5",
        )?;
        assert!(
            art_capture_plan.contains("idx_articles_capture_pub")
                && !art_capture_plan.contains("TEMP B-TREE"),
            "expected ScheduledCapture to use idx_articles_capture_pub, got: {art_capture_plan}"
        );
        let audio_cov_plan = explain_all(
            "EXPLAIN QUERY PLAN
             SELECT COUNT(*), COALESCE(SUM(transcript_text IS NOT NULL), 0)
             FROM blobs INDEXED BY idx_blobs_present_audio
             WHERE status = 'present' AND (mime LIKE 'audio/%' OR transcript_text IS NOT NULL)",
        )?;
        assert!(
            audio_cov_plan.contains("USING INDEX idx_blobs_present_audio"),
            "expected audio coverage to use idx_blobs_present_audio, got: {audio_cov_plan}"
        );
        // Verify VM bytecode reads `transcript_text IS NOT NULL` directly from index cursor 1
        // (zero `Column` reads from table cursor 0, so `DeferredSeek` never touches `blobs` rows).
        let mut table_col_reads = Vec::new();
        {
            let mut st = db.conn().prepare(
                "EXPLAIN
                 SELECT COUNT(*), COALESCE(SUM(transcript_text IS NOT NULL), 0)
                 FROM blobs INDEXED BY idx_blobs_present_audio
                 WHERE status = 'present' AND (mime LIKE 'audio/%' OR transcript_text IS NOT NULL)",
            )?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                let op: String = r.get(1)?;
                let p1: i64 = r.get(2)?;
                let p2: i64 = r.get(3)?;
                if op == "Column" && p1 == 0 {
                    table_col_reads.push((p1, p2));
                }
            }
        }
        assert!(
            table_col_reads.is_empty(),
            "expected zero Column reads from blobs table cursor 0, got: {table_col_reads:?}"
        );

        // Verify civil_from_unix_secs matches SQLite strftime across leap years, pre-1970, and modern dates.
        for ts in [
            -86_400i64,
            -1,
            0,
            1_709_164_800, // 2024-02-29 00:00:00 UTC (leap day)
            1_709_251_199, // 2024-02-29 23:59:59 UTC
            1_798_347_059, // 2026-12-27 UTC
            1_798_347_059 + 8 * 3600,
        ] {
            let expected: String = db.conn().query_row(
                "SELECT strftime('%Y-%m-%d', ?1, 'unixepoch')",
                [ts],
                |r| r.get(0),
            )?;
            let (y, m, d) = civil_from_unix_secs(ts);
            assert_eq!(format!("{y:04}-{m:02}-{d:02}"), expected, "mismatch for ts={ts}");
        }

        // Verify adaptive sender index selection matches timeline results on both small and large rooms,
        // and `status_summary_with_enrich` reuses cached coverage cleanly.
        let bob_small = db.room_messages_filtered("200@chatroom", Some("wxid_bob"), None, 50)?;
        assert!(!bob_small.is_empty());
        db.conn().execute(
            "UPDATE room_stats SET msg_count = 10000 WHERE room_id = '200@chatroom'",
            [],
        )?;
        let bob_sender_idx = db.room_messages_filtered("200@chatroom", Some("wxid_bob"), None, 50)?;
        assert_eq!(
            bob_sender_idx.iter().map(|m| m.id).collect::<Vec<_>>(),
            bob_small.iter().map(|m| m.id).collect::<Vec<_>>()
        );
        if let Some(first) = bob_sender_idx.first() {
            let after_first = db.room_messages_after(
                "200@chatroom",
                Some("wxid_bob"),
                (first.sent_ts, first.sort_seq, first.id),
                50,
            )?;
            assert_eq!(
                after_first.iter().map(|m| m.id).collect::<Vec<_>>(),
                bob_sender_idx.iter().skip(1).map(|m| m.id).collect::<Vec<_>>()
            );
        }
        let cached_status = db.status_summary_with_enrich(Some((11, 22, 33, 44)))?;
        assert_eq!(
            (
                cached_status.ocr_done,
                cached_status.ocr_total,
                cached_status.voice_done,
                cached_status.voice_total,
            ),
            (11, 22, 33, 44)
        );

        // Populate sqlite_stat1 so SQLite's cost planner sees partial-index selectivity.
        db.conn().execute("ANALYZE", [])?;
        // Verify query plans use the new indexes (no full table scan on article_refs or messages)
        let ar_plan: String = db.conn().query_row(
            "EXPLAIN QUERY PLAN SELECT article_id FROM article_refs WHERE message_id = 1",
            [],
            |r| r.get(3),
        )?;
        assert!(
            ar_plan.contains("idx_article_refs_msg"),
            "expected idx_article_refs_msg, got: {ar_plan}"
        );
        let link_plan: String = db.conn().query_row(
            "EXPLAIN QUERY PLAN SELECT id, sender, outgoing FROM messages
             WHERE room_id = '200@chatroom'
               AND msg_type = 49 AND sub_type IN (3, 4, 5, 24, 44, 53, 68, 92, 135)
             ORDER BY sent_ts DESC, sort_seq DESC, id DESC LIMIT 10",
            [],
            |r| r.get(3),
        )?;
        assert!(
            link_plan.contains("idx_messages_room_link"),
            "expected idx_messages_room_link, got: {link_plan}"
        );

        // Verify room_media PK scan avoids touching messages table
        let mut senders_plan_lines = Vec::new();
        {
            let mut st = db.conn().prepare(
                "EXPLAIN QUERY PLAN
                 SELECT rm.sender, rm.outgoing, COUNT(*)
                 FROM room_media rm
                 WHERE rm.room_id = '200@chatroom' AND rm.role = 'image'
                 GROUP BY rm.outgoing, rm.sender",
            )?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                senders_plan_lines.push(r.get::<_, String>(3)?);
            }
        }
        let senders_plan = senders_plan_lines.join(" | ");
        assert!(
            senders_plan.contains("USING PRIMARY KEY") && !senders_plan.contains("messages"),
            "expected room_media PK scan without touching messages, got: {senders_plan}"
        );

        // Verify WHEN guard prevents unnecessary room_media delete+reinsert when unrelated columns change
        let changes_before_noop = db.conn().total_changes();
        db.conn().execute(
            "UPDATE messages SET recalled = 1, sender = sender, sent_ts = sent_ts, sort_seq = sort_seq, outgoing = outgoing WHERE id = ?1",
            [bob_page.items[0].message_id],
        )?;
        assert_eq!(
            db.conn().total_changes() - changes_before_noop,
            1,
            "WHEN guard must prevent trg_msg_au_room_media from rewriting room_media when key fields are unchanged"
        );

        // Verify triggers keep room_media consistent on message UPDATE, attachment role UPDATE, and DELETE
        let bob_msg_id = bob_page.items[0].message_id;
        db.conn().execute(
            "UPDATE messages SET sender = 'wxid_alice', sent_ts = 2500 WHERE id = ?1",
            [bob_msg_id],
        )?;
        let after_upd = db.list_room_media_senders("200@chatroom", "image")?;
        assert_eq!(after_upd.filtered_total(Some("wxid_bob")), 0);
        assert_eq!(after_upd.filtered_total(Some("wxid_alice")), 2);
        let newest_img = db.list_room_media("200@chatroom", "image", None, 1, None, false)?;
        assert_eq!(newest_img.items[0].message_id, bob_msg_id);
        assert_eq!(newest_img.items[0].sent_ts, 2500);

        db.conn().execute(
            "UPDATE message_attachments SET role = 'video' WHERE message_id = ?1",
            [bob_msg_id],
        )?;
        assert_eq!(
            db.list_room_media_senders("200@chatroom", "image")?.total,
            3
        );
        assert_eq!(
            db.list_room_media_senders("200@chatroom", "video")?.total,
            1
        );

        db.conn()
            .execute("DELETE FROM messages WHERE id = ?1", [bob_msg_id])?;
        assert_eq!(
            db.list_room_media_senders("200@chatroom", "video")?.total,
            0
        );
        Ok(())
    }

    #[test]
    fn room_media_exposes_video_quality_and_mime_for_thumb_vs_original() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "wxid_me")?;
        let thumb_bytes = b"\xFF\xD8\xFF\xE0thumb-jpeg-bytes".to_vec();
        let mp4_bytes = b"\x00\x00\x00\x18ftypisomvideo-bytes".to_vec();
        let thumb_sha = objects::put_bytes(db.paths(), &thumb_bytes)?.0;
        let mp4_sha = objects::put_bytes(db.paths(), &mp4_bytes)?.0;

        let batch = vec![
            IngestRecord::Message(MessageInput {
                msg_key: "v_thumb".into(),
                source_key: None,
                room_id: "300@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 43,
                sub_type: 0,
                sent_ts: 1000,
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
                    role: "video".into(),
                    quality: "thumb".into(),
                    blob_sha256: Some(thumb_sha.clone()),
                    thumb_sha256: Some(thumb_sha.clone()),
                    bytes: Some(thumb_bytes.len() as u64),
                    mime: Some("image/jpeg".into()),
                    filename: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                }],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "v_orig".into(),
                source_key: None,
                room_id: "300@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 43,
                sub_type: 0,
                sent_ts: 2000,
                sort_seq: 2,
                outgoing: false,
                recalled: false,
                text: String::new(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![AttachmentInput {
                    slot: "main".into(),
                    role: "video".into(),
                    quality: "original".into(),
                    blob_sha256: Some(mp4_sha.clone()),
                    thumb_sha256: Some(thumb_sha.clone()),
                    bytes: Some(mp4_bytes.len() as u64),
                    mime: Some("video/mp4".into()),
                    filename: None,
                    duration_ms: Some(12_000),
                    width: None,
                    height: None,
                }],
            }),
        ];
        db.ingest_batch(&batch)?;

        let page = db.list_room_media("300@chatroom", "video", None, 10, None, false)?;
        assert_eq!(page.items.len(), 2);
        // Ordered newest first: original MP4, then thumb-only JPEG cover.
        assert_eq!(page.items[0].quality.as_deref(), Some("original"));
        assert_eq!(page.items[0].mime.as_deref(), Some("video/mp4"));
        assert_eq!(page.items[0].blob_status.as_deref(), Some("present"));
        assert_eq!(page.items[1].quality.as_deref(), Some("thumb"));
        assert_eq!(page.items[1].mime.as_deref(), Some("image/jpeg"));
        assert_eq!(page.items[1].blob_status.as_deref(), Some("present"));

        // Verify find_thumb_upgrade_targets returns only non-original matches for the requested role.
        let targets = db.find_thumb_upgrade_targets(&[
            ThumbUpgradeQuery {
                thumb_sha256: thumb_sha.clone(),
                role: "video".into(),
                candidate_bytes: None,
            },
            ThumbUpgradeQuery {
                thumb_sha256: thumb_sha.clone(),
                role: "image".into(),
                candidate_bytes: None,
            },
        ])?;
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].msg_key, "v_thumb");
        assert_eq!(targets[0].slot, "main");
        assert_eq!(targets[0].role, "video");
        assert_eq!(targets[0].room_id, "300@chatroom");
        assert_eq!(targets[0].msg_type, 43);
        Ok(())
    }

    #[test]
    fn external_link_card_meta_hydrates_messages_and_room_media_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "wxid_me")?;

        let xhs_raw = serde_json::json!({
            "msg_type": 49,
            "sub_type": 4,
            "content": "<msg><appmsg><title>Hotel Review</title><des>Great view</des><type>4</type><url>https://www.example.com/item/42?a=1&amp;b=2</url></appmsg><appinfo><appname>ExampleApp</appname></appinfo></msg>"
        })
        .to_string();
        let stub_raw = serde_json::json!({
            "msg_type": 49,
            "sub_type": 24,
            "content": "<msg><appmsg><title>Note</title><type>24</type><url>https://support.weixin.qq.com/update/</url></appmsg></msg>"
        })
        .to_string();
        let article_raw = serde_json::json!({
            "msg_type": 49,
            "sub_type": 5,
            "content": "<msg><appmsg><title>MP Post</title><type>5</type><url>https://mp.weixin.qq.com/s/demo123</url></appmsg></msg>"
        })
        .to_string();

        let batch = vec![
            IngestRecord::Message(MessageInput {
                msg_key: "m_video_link".into(),
                source_key: None,
                room_id: "300@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 49,
                sub_type: 4,
                sent_ts: 1000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[视频链接] Hotel Review — Great view".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: xhs_raw,
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m_note_stub".into(),
                source_key: None,
                room_id: "300@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 49,
                sub_type: 24,
                sent_ts: 1100,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[笔记] Note".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: stub_raw,
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m_article".into(),
                source_key: None,
                room_id: "300@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 49,
                sub_type: 5,
                sent_ts: 1200,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[链接] MP Post".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: article_raw,
                attachments: vec![],
            }),
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:s:demo123".into(),
                publisher_id: "gh_demo".into(),
                publisher_name: Some("DemoPub".into()),
                title: Some("MP Post".into()),
                author: None,
                published_ts: Some(1200),
                canonical_url: "https://mp.weixin.qq.com/s/demo123".into(),
                capture_state: "complete".into(),
                html_sha256: None,
                body_text: String::new(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: Some("m_article".into()),
                ref_item_index: 0,
            }),
        ];
        db.ingest_batch(&batch)?;

        // Timeline hydration: external video link gets url + source; stub gets none; archived article stays in amap
        let rows = db.room_messages_filtered("300@chatroom", None, None, 10)?;
        let amap = db.message_article_refs(&rows)?;
        let lmap = db.message_link_meta(&rows, &amap)?;

        let video_row = rows.iter().find(|r| r.msg_key == "m_video_link").unwrap();
        let stub_row = rows.iter().find(|r| r.msg_key == "m_note_stub").unwrap();
        let art_row = rows.iter().find(|r| r.msg_key == "m_article").unwrap();

        assert_eq!(
            lmap.get(&video_row.id).and_then(|m| m.url.as_deref()),
            Some("https://www.example.com/item/42?a=1&b=2")
        );
        assert_eq!(
            lmap.get(&video_row.id).and_then(|m| m.source.as_deref()),
            Some("ExampleApp")
        );
        assert!(!lmap.contains_key(&stub_row.id));
        assert!(!lmap.contains_key(&art_row.id));
        assert!(amap.contains_key(&art_row.id));

        // InfoPane "link" tab hydration
        let media = db.list_room_media("300@chatroom", "link", None, 10, None, true)?;
        assert_eq!(media.items.len(), 3);
        let m_art = media
            .items
            .iter()
            .find(|it| it.message_id == art_row.id)
            .unwrap();
        assert!(m_art.article_id.is_some());
        assert_eq!(
            m_art.link_url.as_deref(),
            Some("https://mp.weixin.qq.com/s/demo123")
        );

        let m_vid = media
            .items
            .iter()
            .find(|it| it.message_id == video_row.id)
            .unwrap();
        assert!(m_vid.article_id.is_none());
        assert_eq!(
            m_vid.link_url.as_deref(),
            Some("https://www.example.com/item/42?a=1&b=2")
        );
        assert_eq!(m_vid.link_source.as_deref(), Some("ExampleApp"));

        let m_stub = media
            .items
            .iter()
            .find(|it| it.message_id == stub_row.id)
            .unwrap();
        assert!(m_stub.article_id.is_none());
        assert!(m_stub.link_url.is_none());
        Ok(())
    }

    #[test]
    fn snapshot_to_writer_streams_consistent_db_while_allowing_concurrent_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "wxid_owner")?;
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:room_snap:1".into(),
            source_key: None,
            room_id: "room_snap".into(),
            sender: "wxid_alice".into(),
            server_id: Some(1),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1000,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "before snapshot".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        })])?;
        drop(db);

        // Writer that triggers a concurrent write on the first write() call to verify `write.lock`
        // has already been released and WAL READ_LOCK(0) keeps the streamed DB snapshot pristine.
        struct ConcurrentWriter {
            root: PathBuf,
            triggered: bool,
            buf: Vec<u8>,
        }
        impl Write for ConcurrentWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if !self.triggered {
                    self.triggered = true;
                    let mut live = ArchiveDb::open(&self.root)
                        .map_err(|e| io::Error::other(format!("{e:#}")))?;
                    live.ingest_batch(&[IngestRecord::Message(MessageInput {
                        msg_key: "srv:room_snap:2".into(),
                        source_key: None,
                        room_id: "room_snap".into(),
                        sender: "wxid_bob".into(),
                        server_id: Some(2),
                        msg_type: 1,
                        sub_type: 0,
                        sent_ts: 2000,
                        sort_seq: 1,
                        outgoing: false,
                        recalled: false,
                        text: "during snapshot".into(),
                        reply_to_key: None,
                        forwarded_json: None,
                        recall_target_server_id: None,
                        raw_json: "{}".into(),
                        attachments: vec![],
                    })])
                    .map_err(|e| io::Error::other(format!("{e:#}")))?;
                }
                self.buf.extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut cw = ConcurrentWriter {
            root: dir.path().to_path_buf(),
            triggered: false,
            buf: Vec::new(),
        };
        let excl = dir.path().join("corrupt.exclude");
        let rep = ArchiveDb::snapshot_to_writer(dir.path(), &mut cw, Some(&excl))?;
        assert!(cw.triggered);
        assert_eq!(rep.bytes as usize, cw.buf.len());
        assert!(excl.exists());

        // Write streamed bytes to a standalone SQLite file and verify integrity + point-in-time isolation.
        let restored = dir.path().join("restored.db");
        fs::write(&restored, &cw.buf)?;
        let rconn = Connection::open(&restored)?;
        let check: String = rconn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        assert_eq!(check, "ok");
        let snap_count: i64 =
            rconn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        assert_eq!(snap_count, 1, "snapshot must isolate concurrent post-pin writes");

        // Live archive must have both messages intact.
        let live_ro = ArchiveDb::open_readonly(dir.path())?;
        let live_count: i64 =
            live_ro
                .conn()
                .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        assert_eq!(live_count, 2);
        Ok(())
    }

    #[test]
    fn ingest_skips_local_state_write_and_recall_skips_index_dirty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "self_acc")?;
        let state_before = db.load_local_state()?;
        assert_eq!(state_before.last_ingest_ms, None);

        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:room_wa:100".into(),
            source_key: None,
            room_id: "room_wa".into(),
            sender: "wxid_alice".into(),
            server_id: Some(100),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_000,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "hello world".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        })])?;
        assert_eq!(
            db.load_local_state()?.last_ingest_ms,
            None,
            "ingest_batch must not rewrite local_state.json to avoid write amplification"
        );
        assert!(
            db.status_summary()?.last_ingest_ms.is_some(),
            "status_summary must still derive last_ingest_ms from SQLite"
        );

        // Drain index_dirty, then ingest an independent recall notice targeting server_id 100.
        db.conn().execute("DELETE FROM index_dirty", [])?;
        db.ingest_batch(&[IngestRecord::Recall {
            room_id: "room_wa".into(),
            target_server_id: 100,
        }])?;
        let recalled: i64 = db.conn().query_row(
            "SELECT recalled FROM messages WHERE msg_key = 'srv:room_wa:100'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(recalled, 1);
        let dirty_count: i64 =
            db.conn()
                .query_row("SELECT COUNT(*) FROM index_dirty", [], |r| r.get(0))?;
        assert_eq!(
            dirty_count, 0,
            "toggling recalled must not enqueue redundant Tantivy index_dirty writes"
        );
        Ok(())
    }

    #[test]
    fn cold_message_raw_write_time_meta_and_normalized_child_tables() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "self_acc")?;

        let art_sha = objects::sha256_bytes(b"article-img");
        let mom_sha = objects::sha256_bytes(b"moment-img");
        let link_raw = serde_json::json!({
            "msg_type": 49,
            "sub_type": 5,
            "content": "<msg><appmsg><title>Card</title><url>https://example.com/a</url></appmsg><appinfo><appname>DemoApp</appname></appinfo></msg>"
        })
        .to_string();

        db.ingest_batch(&[
            IngestRecord::Message(MessageInput {
                msg_key: "loc:b1:room_v4:1".into(),
                source_key: Some("b1:room_v4:1".into()),
                room_id: "room_v4".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 49,
                sub_type: 5,
                sent_ts: 1_700_000_000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "Card".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: link_raw.clone(),
                attachments: vec![],
            }),
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:biz:1:0".into(),
                publisher_id: "gh_test".into(),
                publisher_name: None,
                title: Some("Art".into()),
                author: None,
                published_ts: Some(1_700_000_000),
                canonical_url: "https://mp.weixin.qq.com/s/test".into(),
                capture_state: "complete".into(),
                html_sha256: None,
                body_text: "body".into(),
                assets: BTreeMap::from([("https://mmbiz.qpic.cn/1".into(), art_sha.clone())]),
                force: false,
                ref_msg_key: None,
                ref_item_index: 0,
            }),
            IngestRecord::Moment(MomentInput {
                tid: "mom_1".into(),
                author: "wxid_alice".into(),
                posted_ts: 1_700_000_010,
                text: "nice photo".into(),
                location: None,
                link_title: None,
                link_url: None,
                media_json: Some(
                    serde_json::json!([{"blob_sha256": mom_sha}]).to_string(),
                ),
                likes_json: None,
                comments_json: None,
                raw_xml: "<TimelineObject/>".into(),
            }),
        ])?;

        // 1. Hot messages.raw_json is empty, cold message_raw holds zstd bytes, and meta_json is populated.
        let (mid, inline_raw, meta_json): (i64, String, Option<String>) = db.conn().query_row(
            "SELECT id, raw_json, meta_json FROM messages WHERE source_key = 'b1:room_v4:1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(inline_raw, "");
        assert!(meta_json.as_deref().unwrap_or("").contains("https://example.com/a"));
        assert_eq!(db.load_message_raw_json(mid)?.as_deref(), Some(link_raw.as_str()));

        // Link card meta resolves directly from meta_json even if message_raw is deleted.
        db.conn()
            .execute("DELETE FROM message_raw WHERE message_id = ?1", [mid])?;
        let rows = db.room_messages("room_v4", None, 10)?;
        let links = db.message_link_meta(&rows, &HashMap::new())?;
        assert_eq!(
            links.get(&mid).and_then(|l| l.url.as_deref()),
            Some("https://example.com/a")
        );

        // 2. Normalized child tables power indexed blob_refs, blob_refs_batch, maintenance jobs, and tag purges.
        let mrefs = db.blob_refs(&mom_sha)?;
        assert_eq!(mrefs.len(), 1);
        assert_eq!(mrefs[0].kind, "moment");
        let batch_refs = db.blob_refs_batch(std::slice::from_ref(&mom_sha))?;
        assert_eq!(batch_refs.get(&mom_sha).map(Vec::len), Some(1));

        db.record_maintenance_job_finish("verify", 1000, 1200, None, None)?;
        let jobs = db.list_maintenance_jobs()?;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "verify");
        assert_eq!(jobs[0].run_count, 1);
        assert_eq!(jobs[0].last_error, None);
        assert_eq!(jobs[0].last_error_code, None);

        db.record_maintenance_job_finish(
            "verify",
            2000,
            2300,
            Some("disk read failed"),
            Some("io_error"),
        )?;
        let jobs = db.list_maintenance_jobs()?;
        assert_eq!(jobs[0].run_count, 2);
        assert_eq!(jobs[0].last_error.as_deref(), Some("disk read failed"));
        assert_eq!(jobs[0].last_error_code.as_deref(), Some("io_error"));

        db.record_maintenance_job_finish("verify", 3000, 3100, None, None)?;
        let jobs = db.list_maintenance_jobs()?;
        assert_eq!(jobs[0].run_count, 3);
        assert_eq!(jobs[0].last_error, None);
        assert_eq!(jobs[0].last_error_code, None);

        let art_cnt: i64 = db.conn().query_row(
            "SELECT COUNT(*) FROM article_assets WHERE blob_sha256 = ?1",
            [&art_sha],
            |r| r.get(0),
        )?;
        assert_eq!(art_cnt, 1);

        db.set_annotation("message", mid, None, Some(&["keep".into()]))?;
        let mom_id: i64 = db
            .conn()
            .query_row("SELECT id FROM moments LIMIT 1", [], |r| r.get(0))?;
        db.set_annotation("moment", mom_id, Some(Some("memo")), Some(&["travel".into()]))?;
        assert_eq!(db.list_tags()?.len(), 2);
        let purged = db.purge_record("moment", mom_id, true, false)?;
        assert!(purged.blocklisted);
        assert_eq!(db.list_tags()?.len(), 1);
        Ok(())
    }

    #[test]
    fn purge_blob_clears_derived_text_and_reindexes_messages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        let (sha, bytes) = objects::put_bytes(db.paths(), b"secret-media-payload")?;
        let (thumb_sha, thumb_bytes) = objects::put_bytes(db.paths(), b"secret-thumb-payload")?;

        db.ingest_batch(&[
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room:1".into(),
                source_key: None,
                room_id: "room".into(),
                sender: "alice".into(),
                server_id: Some(1),
                msg_type: 3,
                sub_type: 0,
                sent_ts: 100,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "keep body text".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![AttachmentInput {
                    slot: "main".into(),
                    role: "image".into(),
                    quality: "original".into(),
                    blob_sha256: Some(sha.clone()),
                    thumb_sha256: Some(thumb_sha.clone()),
                    bytes: Some(bytes),
                    mime: Some("image/png".into()),
                    filename: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                }],
            }),
            IngestRecord::Blob(BlobInput {
                sha256: thumb_sha.clone(),
                bytes: Some(thumb_bytes),
                mime: Some("image/jpeg".into()),
                media_kind: Some("image".into()),
                ocr_text: None,
                transcript_text: None,
                transcript_segments_json: None,
                enrich_model: None,
            }),
        ])?;

        let segments = r#"[{"text":"secret voice phrase","start_ms":100}]"#;
        db.update_blob_enrichment(
            &sha,
            Some("secret ocr phrase"),
            Some("secret voice phrase"),
            Some(segments),
            Some("test-model"),
        )?;
        crate::search::sync_dirty(&db)?;

        let hit_count = |db: &ArchiveDb, q: &str| -> Result<usize> {
            Ok(crate::search::search_messages(
                db,
                &crate::search::MessageSearchQuery {
                    text: q.into(),
                    limit: 10,
                    ..Default::default()
                },
            )?
            .total)
        };
        assert_eq!(hit_count(&db, "secret ocr phrase")?, 1);
        assert_eq!(hit_count(&db, "secret voice phrase")?, 1);

        // Start a staged rebuild before purging so we also verify index_rebuild_changes tracking.
        let staged = crate::search::rebuild_begin(&db)?.stage()?;
        db.purge_blob(&sha, "privacy", true)?;

        // Derived columns on `blobs` must be cleared immediately.
        let (status, ocr, tr, segs, model): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = db.conn().query_row(
            "SELECT status, ocr_text, transcript_text, transcript_segments_json, enrich_model
             FROM blobs WHERE sha256 = ?1",
            [&sha],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        assert_eq!(status, "purged");
        assert!(ocr.is_none());
        assert!(tr.is_none());
        assert!(segs.is_none());
        assert!(model.is_none());

        // Referencing message is queued in both index_dirty and index_rebuild_changes.
        let rebuild_tracked: i64 = db.conn().query_row(
            "SELECT COUNT(*) FROM index_rebuild_changes WHERE message_id = 1",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(rebuild_tracked, 1);

        // Live sync removes the purged OCR and transcript passages while keeping message body text.
        assert_eq!(crate::search::sync_dirty(&db)?, 1);
        assert_eq!(hit_count(&db, "secret ocr phrase")?, 0);
        assert_eq!(hit_count(&db, "secret voice phrase")?, 0);
        assert_eq!(hit_count(&db, "keep body text")?, 1);

        // Finalizing the in-flight staged rebuild also reflects the purged derived text.
        crate::search::rebuild_finalize_commit(&db, staged)?;
        assert_eq!(hit_count(&db, "secret ocr phrase")?, 0);
        assert_eq!(hit_count(&db, "secret voice phrase")?, 0);
        assert_eq!(hit_count(&db, "keep body text")?, 1);

        // Purging a blob referenced only via thumb_sha256 also enqueues the message dirty.
        db.purge_blob(&thumb_sha, "privacy", false)?;
        let dirty_after_thumb: i64 = db.conn().query_row(
            "SELECT COUNT(*) FROM index_dirty WHERE entity_kind = 'message' AND entity_id = 1",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(dirty_after_thumb, 1);
        Ok(())
    }

    #[test]
    fn upsert_moment_filters_blocked_and_purged_blobs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        let (keep_sha, _) = objects::put_bytes(db.paths(), b"moment-keep-image")?;
        let (purge_sha, _) = objects::put_bytes(db.paths(), b"moment-purge-image")?;
        let blocklisted_sha = objects::sha256_bytes(b"moment-blocklisted-only");

        // Blocklist a blob hash that has never been inserted into `blobs`.
        {
            let tx = db.conn.transaction()?;
            insert_blocklist_tx(&tx, "blob", &blocklisted_sha, now_ms())?;
            tx.commit()?;
        }

        // Ingest an existing moment with two valid blobs, then purge one of them.
        let initial_media = serde_json::json!([
            {"kind": "image", "md5": "m-keep", "url": "https://img.test/keep", "blob_sha256": keep_sha},
            {"kind": "image", "md5": "m-purge", "url": "https://img.test/purge", "blob_sha256": purge_sha},
        ])
        .to_string();
        db.ingest_batch(&[IngestRecord::Moment(MomentInput {
            tid: "tid-existing".into(),
            author: "alice".into(),
            posted_ts: 1000,
            text: "trip".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: Some(initial_media.clone()),
            likes_json: None,
            comments_json: None,
            raw_xml: "<timeline/>".into(),
        })])?;
        db.purge_blob(&purge_sha, "privacy", true)?;

        // Re-scan the existing moment (still carrying the purged blob hash) and ingest a new
        // moment referencing both the purged blob and the blocklisted-only blob.
        let new_moment_media = serde_json::json!([
            {"kind": "image", "md5": "m-purged", "blob_sha256": purge_sha},
            {"kind": "image", "md5": "m-blocked", "blob_sha256": blocklisted_sha},
            {"kind": "image", "md5": "m-valid", "blob_sha256": keep_sha},
        ])
        .to_string();
        db.ingest_batch(&[
            IngestRecord::Moment(MomentInput {
                tid: "tid-existing".into(),
                author: "alice".into(),
                posted_ts: 1000,
                text: "trip".into(),
                location: None,
                link_title: None,
                link_url: None,
                media_json: Some(initial_media),
                likes_json: None,
                comments_json: None,
                raw_xml: "<timeline/>".into(),
            }),
            IngestRecord::Moment(MomentInput {
                tid: "tid-new".into(),
                author: "bob".into(),
                posted_ts: 2000,
                text: "second".into(),
                location: None,
                link_title: None,
                link_url: None,
                media_json: Some(new_moment_media),
                likes_json: None,
                comments_json: None,
                raw_xml: "<timeline/>".into(),
            }),
        ])?;

        for tid in ["tid-existing", "tid-new"] {
            let (mom_id, media_json): (i64, String) = db.conn().query_row(
                "SELECT id, media_json FROM moments WHERE tid = ?1",
                [tid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert!(
                !media_json.contains(&purge_sha),
                "{tid} must not keep purged blob hash in moments.media_json"
            );
            assert!(
                !media_json.contains(&blocklisted_sha),
                "{tid} must not keep blocklisted blob hash in moments.media_json"
            );
            assert!(
                media_json.contains(&keep_sha),
                "{tid} should preserve non-blocked blob hash"
            );

            let linked: Vec<String> = {
                let mut stmt = db
                    .conn()
                    .prepare("SELECT blob_sha256 FROM moment_media WHERE moment_id = ?1")?;
                let rows = stmt
                    .query_map([mom_id], |r| r.get(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            assert_eq!(linked, vec![keep_sha.clone()]);
        }
        Ok(())
    }

    #[test]
    fn repair_article_urls_skips_unsigned_earlier_ref_and_repairs_from_later_ref() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;

        let target_key = "mp:MzA=:100:1";
        let unsigned_url = "https://mp.weixin.qq.com/s?__biz=MzA=&mid=100&idx=1&sn=abc";

        // Message 1 mentions the target article WITHOUT chksm=, alongside another item WITH chksm=
        // so its raw_json passes the coarse `contains("chksm=")` prefilter.
        let xml_first_unsigned = r#"<msg><appmsg><mmreader><category>
            <item><title>Target</title><url>https://mp.weixin.qq.com/s?__biz=MzA=&amp;mid=100&amp;idx=1&amp;sn=abc&amp;scene=0</url></item>
            <item><title>Other</title><url>https://mp.weixin.qq.com/s?__biz=MzA=&amp;mid=100&amp;idx=2&amp;sn=def&amp;chksm=other111</url></item>
        </category></mmreader></appmsg></msg>"#;
        // Message 2 shares the target article WITH chksm=.
        let xml_second_signed = r#"<msg><appmsg>
            <title>Target</title>
            <url>https://mp.weixin.qq.com/s?__biz=MzA=&amp;mid=100&amp;idx=1&amp;sn=abc&amp;chksm=good999</url>
        </appmsg></msg>"#;

        let make_msg = |id: i64, xml: &str| {
            IngestRecord::Message(MessageInput {
                msg_key: format!("srv:room:{id}"),
                source_key: None,
                room_id: "room".into(),
                sender: "alice".into(),
                server_id: Some(id),
                msg_type: 49,
                sub_type: 5,
                sent_ts: id * 100,
                sort_seq: id,
                outgoing: false,
                recalled: false,
                text: String::new(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: serde_json::json!({"content": xml}).to_string(),
                attachments: Vec::new(),
            })
        };

        db.ingest_batch(&[
            make_msg(1, xml_first_unsigned),
            make_msg(2, xml_second_signed),
            IngestRecord::Article(ArticleInput {
                canonical_key: target_key.into(),
                publisher_id: "gh_test".into(),
                publisher_name: None,
                title: Some("Target".into()),
                author: None,
                published_ts: None,
                canonical_url: unsigned_url.into(),
                capture_state: "failed".into(),
                html_sha256: None,
                body_text: String::new(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: Some("srv:room:1".into()),
                ref_item_index: 0,
            }),
            IngestRecord::Article(ArticleInput {
                canonical_key: target_key.into(),
                publisher_id: "gh_test".into(),
                publisher_name: None,
                title: Some("Target".into()),
                author: None,
                published_ts: None,
                canonical_url: unsigned_url.into(),
                capture_state: "failed".into(),
                html_sha256: None,
                body_text: String::new(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: Some("srv:room:2".into()),
                ref_item_index: 0,
            }),
        ])?;

        assert_eq!(db.repair_article_urls()?, 1);
        let (repaired_url, capture_state): (String, String) = db.conn().query_row(
            "SELECT canonical_url, capture_state FROM articles WHERE canonical_key = ?1",
            [target_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert!(repaired_url.contains("chksm=good999"));
        assert_eq!(capture_state, "pending");
        assert_eq!(db.repair_article_urls()?, 0);
        Ok(())
    }

    #[test]
    fn blob_refs_covers_all_reference_sites_via_batch_delegation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        let (sha, len) = objects::put_bytes(db.paths(), b"shared-blob-bytes")?;

        db.ingest_batch(&[
            IngestRecord::Contact(ContactInput {
                handle: "wxid_avatar".into(),
                kind: "person".into(),
                nickname: Some("AvatarUser".into()),
                avatar_sha256: Some(sha.clone()),
                ..Default::default()
            }),
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:biz:1:1".into(),
                publisher_id: "gh_pub".into(),
                publisher_name: Some("Pub".into()),
                title: Some("Art".into()),
                author: None,
                published_ts: Some(1_700_000_010),
                canonical_url: "https://mp.weixin.qq.com/s/art".into(),
                capture_state: "complete".into(),
                html_sha256: Some(sha.clone()),
                body_text: "body".into(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: None,
                ref_item_index: 0,
            }),
            IngestRecord::Emoticon(EmoticonInput {
                md5: "deadbeef01".into(),
                package_id: None,
                caption: Some("smile".into()),
                emoticon_type: None,
                blob_sha256: Some(sha.clone()),
                cdn_url: None,
                thumb_url: None,
                encrypt_url: None,
                aes_key: None,
            }),
        ])?;
        db.conn().execute(
            "INSERT OR IGNORE INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
             VALUES (?1, ?2, 'application/octet-stream', 'file', 'present', 1)",
            params![sha, len as i64],
        )?;

        let refs = db.blob_refs(&sha)?;
        let kinds: BTreeSet<&str> = refs.iter().map(|r| r.kind.as_str()).collect();
        assert!(kinds.contains("contact"), "blob_refs must include contact avatars");
        assert!(kinds.contains("article"), "blob_refs must include article html/assets");
        assert!(kinds.contains("emoticon"), "blob_refs must include emoticon stickers");
        Ok(())
    }

    #[test]
    fn wxid_placeholders_resolved_before_meta_json_on_insert_and_reparse() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        db.ingest_batch(&[IngestRecord::Contact(ContactInput {
            handle: "wxid_alice01".into(),
            kind: "person".into(),
            nickname: Some("Alice".into()),
            ..Default::default()
        })])?;

        let raw_sys = serde_json::json!({
            "content": "<_wc_custom_link_>你领取了$wxid_alice01$的红包</_wc_custom_link_>"
        })
        .to_string();

        // 1. Insert path: resolved_text must be fed into extract_message_meta.
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:room_sys:1".into(),
            source_key: None,
            room_id: "room_sys".into(),
            sender: "wxid_alice01".into(),
            server_id: Some(1),
            msg_type: 10000,
            sub_type: 0,
            sent_ts: 1_700_000_001,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "你领取了$wxid_alice01$的红包".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: raw_sys.clone(),
            attachments: vec![],
        })])?;

        let (text1, meta1): (String, Option<String>) = db.conn().query_row(
            "SELECT text, meta_json FROM messages WHERE msg_key = 'srv:room_sys:1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(text1, "你领取了Alice的红包");
        let meta1 = meta1.expect("meta_json populated on insert");
        assert!(
            meta1.contains("Alice") && !meta1.contains("$wxid_alice01$"),
            "meta_json on insert must contain resolved display name, got: {meta1}"
        );

        // 2. Reparse path: simulate a legacy row whose text and meta_json still hold raw $wxid_...$.
        db.conn().execute(
            "UPDATE messages SET text = '你领取了$wxid_alice01$的红包', meta_json = NULL
             WHERE msg_key = 'srv:room_sys:1'",
            [],
        )?;
        let reparsed = db.reparse_existing_messages_scoped(ReparseScope::OnlySystem)?;
        assert_eq!(reparsed, 1);

        let (text2, meta2): (String, Option<String>) = db.conn().query_row(
            "SELECT text, meta_json FROM messages WHERE msg_key = 'srv:room_sys:1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(text2, "你领取了Alice的红包");
        let meta2 = meta2.expect("meta_json populated on reparse");
        assert!(
            meta2.contains("Alice") && !meta2.contains("$wxid_alice01$"),
            "meta_json on reparse must reflect resolved text in a single pass, got: {meta2}"
        );
        Ok(())
    }

    #[test]
    fn room_kind_detection_consistent_for_wecom_groups_and_moments() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        // Seed rooms without prior contacts rows so SQL fallback and upsert helpers are exercised.
        db.ingest_batch(&[
            IngestRecord::Message(MessageInput {
                msg_key: "srv:wecom:1".into(),
                source_key: None,
                room_id: "123456@im.chatroom".into(),
                sender: "wxid_a".into(),
                server_id: Some(1),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1_700_000_001,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "wecom".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:moments:1".into(),
                source_key: None,
                room_id: "moments".into(),
                sender: "moments".into(),
                server_id: Some(1),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1_700_000_002,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "moment notice".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
        ])?;

        // SQL room kind fallback must classify @im.chatroom as 'group' and 'moments' as 'service'.
        let service_candidates = db.list_room_search_candidates(Some("service"), false)?;
        assert!(
            service_candidates.iter().any(|r| r.room_id == "moments" && r.kind == "service"),
            "moments room must be classified as service in SQL filter"
        );
        let (service_total, service_page) = db.list_rooms_page(Some("service"), false, 0, 10)?;
        assert_eq!(service_total, 1);
        assert_eq!(service_page[0].room_id, "moments");
        assert_eq!(service_page[0].kind, "service");

        // set_room_pinned and SessionMeta upsert must infer the same kinds.
        db.set_room_pinned("123456@im.chatroom", true)?;
        db.set_room_pinned("moments", true)?;
        db.ingest_batch(&[
            IngestRecord::SessionMeta(SessionMetaInput {
                room_id: "999999@im.chatroom".into(),
                is_hidden: false,
                draft: Some("hi".into()),
            }),
            IngestRecord::SessionMeta(SessionMetaInput {
                room_id: "weixin".into(),
                is_hidden: false,
                draft: None,
            }),
        ])?;

        let kind_of = |handle: &str| -> String {
            db.conn()
                .query_row(
                    "SELECT kind FROM contacts WHERE handle = ?1",
                    [handle],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(kind_of("123456@im.chatroom"), "group");
        assert_eq!(kind_of("999999@im.chatroom"), "group");
        assert_eq!(kind_of("moments"), "service");
        assert_eq!(kind_of("weixin"), "service");
        Ok(())
    }

    #[test]
    fn compact_meta_json_avoids_flat_duplication_and_preserves_all_queries() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        let (sticker_sha, sticker_len) = objects::put_bytes(db.paths(), b"fake-sticker-gif")?;

        let transfer_xml = "<msg><appmsg><type>2000</type><wcpayinfo>\
            <paysubtype>1</paysubtype>\
            <feedesc>￥88.50</feedesc>\
            <pay_memo>dinner</pay_memo>\
            <transferid>tx_compact_1</transferid>\
            <payer_username>wxid_alice</payer_username>\
            <receiver_username>wxid_bob</receiver_username>\
            </wcpayinfo></appmsg></msg>";
        let transfer_raw = serde_json::json!({ "content": transfer_xml }).to_string();

        let split_xml = "<msg><appmsg><type>2001</type><wcpayinfo>\
            <sendertitle>Team Lunch</sendertitle>\
            <sceneid>1002</sceneid>\
            <innertype>1</innertype>\
            <nativeurl>wxpay://c2cbizmessagehandler/hongbao/receivehongbao?msgtype=1&amp;channelid=1&amp;sendid=aa_1</nativeurl>\
            </wcpayinfo><title>发起群收款</title></appmsg></msg>";
        let split_raw = serde_json::json!({ "content": split_xml }).to_string();

        let sticker_xml = "<msg><emoji md5=\"AABBCCDD00112233445566778899AABB\" /></msg>";
        let sticker_raw = serde_json::json!({ "content": sticker_xml }).to_string();

        let link_xml = "<msg><appmsg><type>5</type><title>Compact Card</title>\
            <des>Card description</des>\
            <url>https://example.org/compact</url>\
            <sourcedisplayname>CompactApp</sourcedisplayname>\
            </appmsg></msg>";
        let link_raw = serde_json::json!({ "content": link_xml }).to_string();

        let legacy_transfer_xml = "<msg><appmsg><type>2000</type><wcpayinfo>\
            <paysubtype>9</paysubtype>\
            <feedesc>￥12.00</feedesc>\
            <pay_memo>legacy refund</pay_memo>\
            <transferid>tx_legacy_null</transferid>\
            <payer_username>wxid_bob</payer_username>\
            <receiver_username>wxid_alice</receiver_username>\
            </wcpayinfo></appmsg></msg>";
        let legacy_transfer_raw = serde_json::json!({ "content": legacy_transfer_xml }).to_string();

        db.ingest_batch(&[
            IngestRecord::Blob(BlobInput {
                sha256: sticker_sha.clone(),
                bytes: Some(sticker_len),
                mime: Some("image/gif".into()),
                media_kind: Some("image".into()),
                ocr_text: None,
                transcript_text: None,
                transcript_segments_json: None,
                enrich_model: None,
            }),
            IngestRecord::Emoticon(EmoticonInput {
                md5: "aabbccdd00112233445566778899aabb".into(),
                package_id: None,
                caption: Some("wave".into()),
                emoticon_type: Some(2),
                blob_sha256: Some(sticker_sha.clone()),
                cdn_url: None,
                thumb_url: None,
                encrypt_url: None,
                aes_key: None,
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room_c:101".into(),
                source_key: None,
                room_id: "room_c".into(),
                sender: "wxid_alice".into(),
                server_id: Some(101),
                msg_type: 49,
                sub_type: 2000,
                sent_ts: 1_700_000_101,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[发起转账 ¥88.50] dinner".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: transfer_raw,
                attachments: vec![],
            }),
            IngestRecord::Transfer(TransferInput {
                transfer_id: "tx_compact_1".into(),
                kind: "transfer".into(),
                room_id: Some("room_c".into()),
                payer: None,
                receiver: None,
                server_id: Some(101),
                status_code: Some(1),
                begin_ts: Some(1_700_000_101),
                modified_ts: Some(1_700_000_101),
                raw_json: None,
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room_c:102".into(),
                source_key: None,
                room_id: "room_c".into(),
                sender: "wxid_alice".into(),
                server_id: Some(102),
                msg_type: 49,
                sub_type: 2001,
                sent_ts: 1_700_000_102,
                sort_seq: 2,
                outgoing: false,
                recalled: false,
                text: "[群收款] Team Lunch".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: split_raw,
                attachments: vec![],
            }),
            IngestRecord::Transfer(TransferInput {
                transfer_id: "tx_split_1".into(),
                kind: "red_envelope".into(),
                room_id: Some("room_c".into()),
                payer: Some("wxid_alice".into()),
                receiver: None,
                server_id: Some(102),
                status_code: Some(1),
                begin_ts: Some(1_700_000_102),
                modified_ts: Some(1_700_000_102),
                raw_json: None,
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room_c:103".into(),
                source_key: None,
                room_id: "room_c".into(),
                sender: "wxid_alice".into(),
                server_id: Some(103),
                msg_type: 47,
                sub_type: 0,
                sent_ts: 1_700_000_103,
                sort_seq: 3,
                outgoing: false,
                recalled: false,
                text: "[表情]".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: sticker_raw,
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room_c:104".into(),
                source_key: None,
                room_id: "room_c".into(),
                sender: "wxid_alice".into(),
                server_id: Some(104),
                msg_type: 49,
                sub_type: 5,
                sent_ts: 1_700_000_104,
                sort_seq: 4,
                outgoing: false,
                recalled: false,
                text: "[链接] Compact Card".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: link_raw,
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room_c:105".into(),
                source_key: None,
                room_id: "room_c".into(),
                sender: "wxid_bob".into(),
                server_id: Some(105),
                msg_type: 49,
                sub_type: 2000,
                sent_ts: 1_700_000_105,
                sort_seq: 5,
                outgoing: false,
                recalled: false,
                text: "[转账]".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: legacy_transfer_raw,
                attachments: vec![],
            }),
            IngestRecord::Transfer(TransferInput {
                transfer_id: "tx_legacy_null".into(),
                kind: "transfer".into(),
                room_id: Some("room_c".into()),
                payer: None,
                receiver: None,
                server_id: Some(105),
                status_code: Some(3),
                begin_ts: Some(1_700_000_105),
                modified_ts: Some(1_700_000_105),
                raw_json: None,
            }),
        ])?;

        // Verify newly written meta_json is compact (rich-only, no duplicated flat keys).
        for key in [
            "srv:room_c:101",
            "srv:room_c:102",
            "srv:room_c:103",
            "srv:room_c:104",
        ] {
            let meta_json: String = db.conn().query_row(
                "SELECT meta_json FROM messages WHERE msg_key = ?1",
                [key],
                |r| r.get(0),
            )?;
            let parsed: serde_json::Value = serde_json::from_str(&meta_json)?;
            let obj = parsed.as_object().expect("meta_json object");
            assert!(obj.contains_key("rich"), "{key} must store rich payload");
            for legacy_flat_key in [
                "sticker_md5",
                "link_url",
                "link_source",
                "transfer_id",
                "pay_subtype",
                "transfer_payer",
                "transfer_receiver",
                "transfer_amount",
                "transfer_memo",
                "is_group_split",
            ] {
                assert!(
                    !obj.contains_key(legacy_flat_key),
                    "{key} must not duplicate flat key {legacy_flat_key}: {meta_json}"
                );
            }
        }

        // Delete cold message_raw for the 4 compact rows to prove zero cold-table fallback,
        // while turning row 105 into a legacy NULL meta_json row to exercise the O03 batch fallback.
        db.conn().execute_batch(
            "DELETE FROM message_raw WHERE message_id IN (
                 SELECT id FROM messages WHERE msg_key IN (
                     'srv:room_c:101', 'srv:room_c:102', 'srv:room_c:103', 'srv:room_c:104'
                 )
             );
             UPDATE messages SET meta_json = NULL WHERE msg_key = 'srv:room_c:105';",
        )?;

        let rows = db.room_messages("room_c", None, 20)?;
        let by_key: HashMap<&str, &MessageRow> =
            rows.iter().map(|r| (r.msg_key.as_str(), r)).collect();

        // 1. transfer_info_for_messages
        let tinfo = db.transfer_info_for_messages(&rows)?;
        let tx1 = tinfo.get(&by_key["srv:room_c:101"].id).expect("tx1 info");
        assert_eq!(tx1.payer.as_deref(), Some("wxid_alice"));
        assert_eq!(tx1.receiver.as_deref(), Some("wxid_bob"));
        assert_eq!(tx1.pay_subtype.as_deref(), Some("1"));
        assert_eq!(tx1.status_code, Some(1));

        // 2. list_transfers_filtered (compact rich rows + legacy NULL meta_json fallback)
        let transfers = db.list_transfers_filtered(None, None, None, 20)?;
        let t_by_id: HashMap<&str, &TransferRow> = transfers
            .iter()
            .map(|t| (t.transfer_id.as_str(), t))
            .collect();
        let tr1 = t_by_id["tx_compact_1"];
        assert_eq!(tr1.amount.as_deref(), Some("¥88.50"));
        assert_eq!(tr1.memo.as_deref(), Some("dinner"));
        assert_eq!(tr1.payer.as_deref(), Some("wxid_alice"));
        assert_eq!(tr1.receiver.as_deref(), Some("wxid_bob"));
        assert!(!tr1.is_group_split);

        let tr_split = t_by_id["tx_split_1"];
        assert_eq!(tr_split.memo.as_deref(), Some("Team Lunch"));
        assert!(tr_split.is_group_split);

        let tr_legacy = t_by_id["tx_legacy_null"];
        assert_eq!(tr_legacy.amount.as_deref(), Some("¥12.00"));
        assert_eq!(tr_legacy.memo.as_deref(), Some("legacy refund"));
        assert_eq!(tr_legacy.status_code, Some(4)); // paysubtype=9 refunded wins over db status 3

        // 3. message_sticker_blobs
        let sblobs = db.message_sticker_blobs(&rows)?;
        assert_eq!(
            sblobs.get(&by_key["srv:room_c:103"].id).map(String::as_str),
            Some(sticker_sha.as_str())
        );

        // 4. message_link_meta & load_link_card_meta_by_ids (via list_room_media "link")
        let lmeta = db.message_link_meta(&rows, &HashMap::new())?;
        let lm = lmeta.get(&by_key["srv:room_c:104"].id).expect("link meta");
        assert_eq!(lm.url.as_deref(), Some("https://example.org/compact"));
        assert_eq!(lm.source.as_deref(), Some("CompactApp"));

        let link_page = db.list_room_media("room_c", "link", None, 10, None, true)?;
        assert_eq!(link_page.items.len(), 1);
        assert_eq!(
            link_page.items[0].link_url.as_deref(),
            Some("https://example.org/compact")
        );
        assert_eq!(
            link_page.items[0].link_source.as_deref(),
            Some("CompactApp")
        );

        // 5. Read-only compatibility with legacy flat-only meta_json rows
        db.conn().execute(
            "UPDATE messages
             SET meta_json = '{\"link_url\":\"https://legacy.example/x\",\"link_source\":\"OldApp\"}'
             WHERE msg_key = 'srv:room_c:104'",
            [],
        )?;
        let rows2 = db.room_messages("room_c", None, 20)?;
        let lmeta2 = db.message_link_meta(&rows2, &HashMap::new())?;
        let lm2 = lmeta2
            .get(&by_key["srv:room_c:104"].id)
            .expect("legacy flat link meta");
        assert_eq!(lm2.url.as_deref(), Some("https://legacy.example/x"));
        assert_eq!(lm2.source.as_deref(), Some("OldApp"));
        Ok(())
    }

    #[test]
    fn v13_index_merge_changed_column_upserts_and_filter_kind_facets() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = ArchiveDb::init(tmp.path(), "personal")?;

        // 1. Fresh DB has composite idx_att_blob(blob_sha256, role) and no idx_att_image_blob.
        let has_old_idx: bool = db.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_att_image_blob')",
            [],
            |r| r.get(0),
        )?;
        assert!(!has_old_idx);
        let idx_sql: String = db.conn().query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'index' AND name = 'idx_att_blob'",
            [],
            |r| r.get(0),
        )?;
        assert!(idx_sql.contains("(blob_sha256, role)"), "got: {idx_sql}");

        // Simulate v12 -> v13 migration and confirm idx_att_image_blob is dropped and idx_att_blob replaced.
        db.conn().execute_batch(
            "DROP INDEX idx_att_blob;
             CREATE INDEX idx_att_blob ON message_attachments (blob_sha256) WHERE blob_sha256 IS NOT NULL;
             CREATE INDEX idx_att_image_blob ON message_attachments (blob_sha256)
                 WHERE role = 'image' AND blob_sha256 IS NOT NULL;
             PRAGMA user_version = 12;",
        )?;
        drop(db);
        let mut db = ArchiveDb::open(tmp.path())?;
        let ver: i64 = db
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        assert_eq!(ver, EXTENSIONS_VERSION);
        let has_old_after: bool = db.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_att_image_blob')",
            [],
            |r| r.get(0),
        )?;
        assert!(!has_old_after);

        // 2. Changed-column-only upserts for articles & moments skip no-op updates.
        let art = ArticleInput {
            canonical_key: "mp:s:o09".into(),
            publisher_id: "gh_o09".into(),
            publisher_name: Some("Pub".into()),
            title: Some("Original Title".into()),
            author: None,
            published_ts: Some(1_700_000_000),
            canonical_url: "https://mp.weixin.qq.com/s/o09".into(),
            capture_state: "partial".into(),
            html_sha256: None,
            body_text: "body content".into(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        };
        let mom = MomentInput {
            tid: "mom_o09".into(),
            author: "wxid_a".into(),
            posted_ts: 1_700_000_100,
            text: "moment body".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: None,
            likes_json: Some("[\"wxid_b\"]".into()),
            comments_json: None,
            raw_xml: "<TimelineObject/>".into(),
        };
        db.ingest_batch(&[
            IngestRecord::Article(art.clone()),
            IngestRecord::Moment(mom.clone()),
        ])?;
        db.conn().execute_batch(
            "UPDATE articles SET updated_ms = 12345 WHERE canonical_key = 'mp:s:o09';
             UPDATE moments SET updated_ms = 12345 WHERE tid = 'mom_o09';",
        )?;
        // Identical re-ingest must perform zero UPDATE (updated_ms stays 12345).
        db.ingest_batch(&[
            IngestRecord::Article(art.clone()),
            IngestRecord::Moment(mom.clone()),
        ])?;
        let art_upd: i64 = db.conn().query_row(
            "SELECT updated_ms FROM articles WHERE canonical_key = 'mp:s:o09'",
            [],
            |r| r.get(0),
        )?;
        let mom_upd: i64 = db.conn().query_row(
            "SELECT updated_ms FROM moments WHERE tid = 'mom_o09'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(art_upd, 12345, "no-op article upsert must not rewrite row");
        assert_eq!(mom_upd, 12345, "no-op moment upsert must not rewrite row");

        // Changing a single field updates it while preserving untouched columns.
        let mut art2 = art;
        art2.title = Some("Updated Title".into());
        let mut mom2 = mom;
        mom2.likes_json = Some("[\"wxid_b\",\"wxid_c\"]".into());
        db.ingest_batch(&[IngestRecord::Article(art2), IngestRecord::Moment(mom2)])?;
        let (art_title, art_body, art_upd2): (Option<String>, String, i64) = db.conn().query_row(
            "SELECT title, body_text, updated_ms FROM articles WHERE canonical_key = 'mp:s:o09'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(art_title.as_deref(), Some("Updated Title"));
        assert_eq!(art_body, "body content");
        assert_ne!(art_upd2, 12345);
        let (mom_likes, mom_xml, mom_upd2): (Option<String>, String, i64) = db.conn().query_row(
            "SELECT likes_json, raw_xml, updated_ms FROM moments WHERE tid = 'mom_o09'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(mom_likes.as_deref(), Some("[\"wxid_b\",\"wxid_c\"]"));
        assert_eq!(mom_xml, "<TimelineObject/>");
        assert_ne!(mom_upd2, 12345);

        // 3. Collapsed single-query kind facets in filter_messages + enrich_coverage via idx_att_blob.
        let img_bytes = vec![0xABu8; 12 * 1024];
        let (img_sha, img_len) = objects::put_bytes(db.paths(), &img_bytes)?;
        let (aud_sha, aud_len) = objects::put_bytes(db.paths(), b"fake-audio")?;
        db.ingest_batch(&[
            IngestRecord::Blob(BlobInput {
                sha256: img_sha.clone(),
                bytes: Some(img_len),
                mime: Some("image/jpeg".into()),
                media_kind: Some("image".into()),
                ocr_text: Some("receipt total".into()),
                transcript_text: None,
                transcript_segments_json: None,
                enrich_model: None,
            }),
            IngestRecord::Blob(BlobInput {
                sha256: aud_sha.clone(),
                bytes: Some(aud_len),
                mime: Some("audio/ogg".into()),
                media_kind: Some("audio".into()),
                ocr_text: None,
                transcript_text: Some("spoken note".into()),
                transcript_segments_json: None,
                enrich_model: None,
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room_f:1".into(),
                source_key: None,
                room_id: "room_f".into(),
                sender: "wxid_a".into(),
                server_id: Some(1),
                msg_type: 3,
                sub_type: 0,
                sent_ts: 1_700_000_201,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "caption".into(),
                reply_to_key: None,
                forwarded_json: Some("[{\"text\":\"fwd\"}]".into()),
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![AttachmentInput {
                    slot: "main".into(),
                    role: "image".into(),
                    quality: "original".into(),
                    blob_sha256: Some(img_sha),
                    thumb_sha256: None,
                    bytes: Some(img_len),
                    mime: Some("image/jpeg".into()),
                    filename: Some("receipt.jpg".into()),
                    duration_ms: None,
                    width: Some(100),
                    height: Some(100),
                }],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room_f:2".into(),
                source_key: None,
                room_id: "room_f".into(),
                sender: "wxid_a".into(),
                server_id: Some(2),
                msg_type: 34,
                sub_type: 0,
                sent_ts: 1_700_000_202,
                sort_seq: 2,
                outgoing: false,
                recalled: false,
                text: String::new(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![AttachmentInput {
                    slot: "voice".into(),
                    role: "voice".into(),
                    quality: "original".into(),
                    blob_sha256: Some(aud_sha),
                    thumb_sha256: None,
                    bytes: Some(aud_len),
                    mime: Some("audio/ogg".into()),
                    filename: None,
                    duration_ms: Some(1500),
                    width: None,
                    height: None,
                }],
            }),
        ])?;
        assert_eq!(db.enrich_coverage()?, (1, 1, 1, 1));

        let res = db.filter_messages(&crate::search::MessageSearchQuery {
            room: Some("room_f".into()),
            limit: 10,
            ..Default::default()
        })?;
        assert_eq!(res.total, 2);
        assert_eq!(res.facets.kind.get("body"), Some(&1));
        assert_eq!(res.facets.kind.get("ocr"), Some(&1));
        assert_eq!(res.facets.kind.get("voice"), Some(&1));
        assert_eq!(res.facets.kind.get("forward"), Some(&1));
        assert_eq!(res.facets.kind.get("file"), Some(&1));
        Ok(())
    }

    #[test]
    fn moment_context_and_bidirectional_keyset_pagination() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = ArchiveDb::init(tmp.path(), "personal")?;

        // Insert 7 moments including two with equal posted_ts to verify (posted_ts, id) tie-breaking.
        let timestamps = [100, 200, 300, 300, 400, 500, 600];
        let mut ids = Vec::new();
        for (i, ts) in timestamps.iter().enumerate() {
            db.conn.execute(
                "INSERT INTO moments (tid, author, posted_ts, text, raw_xml, updated_ms)
                 VALUES (?1, 'wxid_a', ?2, ?3, '<xml/>', 1)",
                params![format!("tid_{i}"), ts, format!("moment {i}")],
            )?;
            ids.push(db.conn.last_insert_rowid());
        }

        // Newest-first order is ids[6], ids[5], ids[4], ids[3], ids[2], ids[1], ids[0].
        let ctx = db.moment_context(ids[3], 2, 2)?;
        let ctx_ids: Vec<i64> = ctx.iter().map(|m| m.id).collect();
        assert_eq!(ctx_ids, vec![ids[5], ids[4], ids[3], ids[2], ids[1]]);

        let newer = db.list_moments_after((500, ids[5]), 10)?;
        assert_eq!(newer.iter().map(|m| m.id).collect::<Vec<_>>(), vec![ids[6]]);

        let older = db.list_moments_before(Some(200), Some(ids[1]), 10)?;
        assert_eq!(older.iter().map(|m| m.id).collect::<Vec<_>>(), vec![ids[0]]);

        // Missing moment ID returns an error.
        assert!(db.moment_context(999_999, 2, 2).is_err());
        Ok(())
    }

    #[test]
    fn cross_message_image_reuse_hd_upgrade_guards_and_backfill() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "wxid_me")?;

        let make_jpeg = |tag: u8, total_len: usize| -> Vec<u8> {
            let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0, tag];
            v.resize(total_len.saturating_sub(2), tag);
            v.extend_from_slice(&[0xFF, 0xD9]);
            v
        };
        let stage = |db: &ArchiveDb, bytes: &[u8]| -> Result<String> {
            Ok(objects::put_bytes(db.paths(), bytes)?.0)
        };
        let blob_rec = |sha: &str, bytes: usize| {
            IngestRecord::Blob(BlobInput {
                sha256: sha.into(),
                bytes: Some(bytes as u64),
                mime: Some("image/jpeg".into()),
                media_kind: Some("image".into()),
                ocr_text: None,
                transcript_text: None,
                transcript_segments_json: None,
                enrich_model: None,
            })
        };
        let img_msg = |msg_key: &str,
                       room_id: &str,
                       sent_ts: i64,
                       quality: &str,
                       blob_sha: &str,
                       thumb_sha: Option<&str>,
                       bytes: usize| {
            IngestRecord::Message(MessageInput {
                msg_key: msg_key.into(),
                source_key: None,
                room_id: room_id.into(),
                sender: "wxid_alice".into(),
                server_id: Some(sent_ts),
                msg_type: 3,
                sub_type: 0,
                sent_ts,
                sort_seq: sent_ts,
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
                    quality: quality.into(),
                    blob_sha256: Some(blob_sha.into()),
                    thumb_sha256: thumb_sha.map(str::to_string),
                    bytes: Some(bytes as u64),
                    mime: Some("image/jpeg".into()),
                    filename: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                }],
            })
        };

        // 1. Live Direction 1: Room A has mid (4 KiB) and Room C has HD (12 KiB) for thumb_a (>= 1 KiB).
        //    Incoming thumb-only message in Room B must immediately reuse the largest (12 KiB HD) blob.
        let thumb_a = make_jpeg(0x11, 2048);
        let mid_a = make_jpeg(0x12, 4096);
        let hd_a = make_jpeg(0x13, 12_288);
        let thumb_a_sha = stage(&db, &thumb_a)?;
        let mid_a_sha = stage(&db, &mid_a)?;
        let hd_a_sha = stage(&db, &hd_a)?;

        db.ingest_batch(&[
            img_msg("srv:room_a:1", "room_a", 1000, "original", &mid_a_sha, Some(&thumb_a_sha), mid_a.len()),
            img_msg("srv:room_c:2", "room_c", 1001, "original", &hd_a_sha, Some(&thumb_a_sha), hd_a.len()),
        ])?;
        // Direction 2 already upgraded room_a's mid to room_c's larger HD original on ingest!
        let (ra_q, ra_blob): (String, String) = db.conn.query_row(
            "SELECT ma.quality, ma.blob_sha256 FROM message_attachments ma
             JOIN messages m ON m.id = ma.message_id WHERE m.msg_key = 'srv:room_a:1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(ra_q, "original");
        assert_eq!(ra_blob, hd_a_sha);

        // Now Room B arrives with only thumb_a -> immediately promoted to hd_a_sha.
        db.ingest_batch(&[img_msg(
            "srv:room_b:3",
            "room_b",
            1002,
            "thumb",
            &thumb_a_sha,
            Some(&thumb_a_sha),
            thumb_a.len(),
        )])?;
        let (rb_q, rb_blob, rb_thumb): (String, String, Option<String>) = db.conn.query_row(
            "SELECT ma.quality, ma.blob_sha256, ma.thumb_sha256 FROM message_attachments ma
             JOIN messages m ON m.id = ma.message_id WHERE m.msg_key = 'srv:room_b:3'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(rb_q, "original");
        assert_eq!(rb_blob, hd_a_sha);
        assert_eq!(rb_thumb.as_deref(), Some(thumb_a_sha.as_str()));

        // Anti-downgrade guard: re-ingesting smaller mid_a into room_c must NOT overwrite hd_a!
        db.ingest_batch(&[img_msg(
            "srv:room_c:2",
            "room_c",
            1001,
            "original",
            &mid_a_sha,
            Some(&thumb_a_sha),
            mid_a.len(),
        )])?;
        let rc_blob: String = db.conn.query_row(
            "SELECT ma.blob_sha256 FROM message_attachments ma
             JOIN messages m ON m.id = ma.message_id WHERE m.msg_key = 'srv:room_c:2'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(rc_blob, hd_a_sha);

        // 2. Live Direction 2 + HD upgrade: Room D arrives with thumb_b first, then Room E arrives
        //    with mid_b (4 KiB), then Room E upgrades to hd_b (16 KiB). Both rooms track the best blob.
        let thumb_b = make_jpeg(0x21, 2048);
        let mid_b = make_jpeg(0x22, 4096);
        let hd_b = make_jpeg(0x23, 16_384);
        let thumb_b_sha = stage(&db, &thumb_b)?;
        let mid_b_sha = stage(&db, &mid_b)?;
        let hd_b_sha = stage(&db, &hd_b)?;

        db.ingest_batch(&[img_msg(
            "srv:room_d:10",
            "room_d",
            2000,
            "thumb",
            &thumb_b_sha,
            Some(&thumb_b_sha),
            thumb_b.len(),
        )])?;
        db.ingest_batch(&[img_msg(
            "srv:room_e:11",
            "room_e",
            2001,
            "original",
            &mid_b_sha,
            Some(&thumb_b_sha),
            mid_b.len(),
        )])?;
        let (rd_q, rd_blob): (String, String) = db.conn.query_row(
            "SELECT ma.quality, ma.blob_sha256 FROM message_attachments ma
             JOIN messages m ON m.id = ma.message_id WHERE m.msg_key = 'srv:room_d:10'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(rd_q, "original");
        assert_eq!(rd_blob, mid_b_sha);

        // find_thumb_upgrade_targets: candidate_bytes=None skips original; candidate_bytes=16000 matches;
        // candidate_bytes=4000 skips (no self-match).
        assert!(db
            .find_thumb_upgrade_targets(&[ThumbUpgradeQuery {
                thumb_sha256: thumb_b_sha.clone(),
                role: "image".into(),
                candidate_bytes: None,
            }])?
            .is_empty());
        assert!(db
            .find_thumb_upgrade_targets(&[ThumbUpgradeQuery {
                thumb_sha256: thumb_b_sha.clone(),
                role: "image".into(),
                candidate_bytes: Some(4000),
            }])?
            .is_empty());
        let hd_targets = db.find_thumb_upgrade_targets(&[ThumbUpgradeQuery {
            thumb_sha256: thumb_b_sha.clone(),
            role: "image".into(),
            candidate_bytes: Some(16_000),
        }])?;
        assert_eq!(hd_targets.len(), 2);
        assert!(hd_targets.iter().all(|m| {
            m.quality.as_deref() == Some("original")
                && m.blob_sha256.as_deref() == Some(mid_b_sha.as_str())
                && m.blob_bytes == Some(mid_b.len() as u64)
        }));

        // Deliver hd_b to room_e -> upgrades both room_e and sibling room_d to hd_b!
        db.ingest_batch(&[img_msg(
            "srv:room_e:11",
            "room_e",
            2001,
            "original",
            &hd_b_sha,
            Some(&thumb_b_sha),
            hd_b.len(),
        )])?;
        for mk in ["srv:room_d:10", "srv:room_e:11"] {
            let b: String = db.conn.query_row(
                "SELECT ma.blob_sha256 FROM message_attachments ma
                 JOIN messages m ON m.id = ma.message_id WHERE m.msg_key = ?1",
                [mk],
                |r| r.get(0),
            )?;
            assert_eq!(b, hd_b_sha, "expected HD upgrade for {mk}");
        }

        // 3. Tiny (< 1 KiB) blank placeholder thumbnail must NOT cross-reuse across messages.
        let thumb_tiny = make_jpeg(0x31, 883);
        let orig_tiny = make_jpeg(0x32, 8192);
        let thumb_tiny_sha = stage(&db, &thumb_tiny)?;
        let orig_tiny_sha = stage(&db, &orig_tiny)?;
        db.ingest_batch(&[
            img_msg("srv:room_t1:20", "room_t1", 3000, "original", &orig_tiny_sha, Some(&thumb_tiny_sha), orig_tiny.len()),
            img_msg("srv:room_t2:21", "room_t2", 3001, "thumb", &thumb_tiny_sha, Some(&thumb_tiny_sha), thumb_tiny.len()),
        ])?;
        let (t2_q, t2_blob): (String, String) = db.conn.query_row(
            "SELECT ma.quality, ma.blob_sha256 FROM message_attachments ma
             JOIN messages m ON m.id = ma.message_id WHERE m.msg_key = 'srv:room_t2:21'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(t2_q, "thumb");
        assert_eq!(t2_blob, thumb_tiny_sha);

        // 4. Historical backfill (`repair_reusable_image_originals`): simulate pre-existing archive rows
        //    (mid original, HD original with OCR, thumb with thumb_sha, thumb with NULL thumb_sha,
        //    purged original, and tiny-thumb row).
        let thumb_c = make_jpeg(0x41, 2048);
        let mid_c = make_jpeg(0x42, 4096);
        let hd_c = make_jpeg(0x43, 14_336);
        let purged_c = make_jpeg(0x44, 5120);
        let thumb_c_sha = stage(&db, &thumb_c)?;
        let mid_c_sha = stage(&db, &mid_c)?;
        let hd_c_sha = stage(&db, &hd_c)?;
        let purged_c_sha = stage(&db, &purged_c)?;

        // Install blobs into objects/ and mark hd_c with OCR text and purged_c as purged.
        db.ingest_batch(&[
            blob_rec(&thumb_c_sha, thumb_c.len()),
            blob_rec(&mid_c_sha, mid_c.len()),
            blob_rec(&hd_c_sha, hd_c.len()),
            blob_rec(&purged_c_sha, purged_c.len()),
        ])?;
        db.conn.execute(
            "UPDATE blobs SET ocr_text = 'invoice 9981' WHERE sha256 = ?1",
            [&hd_c_sha],
        )?;
        db.purge_blob(&purged_c_sha, "owner purge", false)?;

        // Insert raw pre-existing rows bypassing live reuse so repair_reusable_image_originals has real work.
        let seed_raw_msg = |db: &ArchiveDb, key: &str, ts: i64, q: &str, b: &str, t: Option<&str>| -> Result<i64> {
            db.conn.execute(
                "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, text, raw_json, updated_ms)
                 VALUES (?1, 'room_hist', 'wxid_alice', 3, 0, ?2, ?2, '', '', 1)",
                params![key, ts],
            )?;
            let id = db.conn.last_insert_rowid();
            db.conn.execute(
                "INSERT INTO message_attachments (message_id, slot, role, quality, blob_sha256, thumb_sha256)
                 VALUES (?1, 'main', 'image', ?2, ?3, ?4)",
                params![id, q, b, t],
            )?;
            Ok(id)
        };
        let id_mid = seed_raw_msg(&db, "srv:room_hist:1", 4001, "original", &mid_c_sha, Some(&thumb_c_sha))?;
        let _id_hd = seed_raw_msg(&db, "srv:room_hist:2", 4002, "original", &hd_c_sha, Some(&thumb_c_sha))?;
        let id_t1 = seed_raw_msg(&db, "srv:room_hist:3", 4003, "thumb", &thumb_c_sha, Some(&thumb_c_sha))?;
        let id_t2 = seed_raw_msg(&db, "srv:room_hist:4", 4004, "thumb", &thumb_c_sha, None)?;
        let id_purged = seed_raw_msg(&db, "srv:room_hist:5", 4005, "original", &purged_c_sha, Some(&thumb_c_sha))?;
        db.conn.execute("DELETE FROM index_dirty", [])?;

        let rep = db.repair_reusable_image_originals()?;
        assert_eq!(rep.thumbs_upgraded, 2);
        assert_eq!(rep.hd_upgraded, 1);
        assert_eq!(rep.messages_dirtied, 3);

        for upgraded_id in [id_mid, id_t1, id_t2] {
            let (q, b, t): (String, String, Option<String>) = db.conn.query_row(
                "SELECT quality, blob_sha256, thumb_sha256 FROM message_attachments WHERE message_id = ?1",
                [upgraded_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(q, "original");
            assert_eq!(b, hd_c_sha);
            assert_eq!(t.as_deref(), Some(thumb_c_sha.as_str()));
        }
        // Purged row must remain untouched!
        let p_blob: String = db.conn.query_row(
            "SELECT blob_sha256 FROM message_attachments WHERE message_id = ?1",
            [id_purged],
            |r| r.get(0),
        )?;
        assert_eq!(p_blob, purged_c_sha);

        // Second run is strictly idempotent.
        let rep2 = db.repair_reusable_image_originals()?;
        assert_eq!(rep2, ImageReuseReport::default());
        Ok(())
    }

    #[test]
    fn prune_orphan_blobs_respects_all_ref_sites_age_window_purged_tombstones_and_dry_run() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "wxid_me")?;

        let old_ts = now_ms() - 48 * 3600 * 1000;
        let old_mtime = std::time::SystemTime::now() - Duration::from_secs(48 * 3600);

        let put_old = |db: &mut ArchiveDb, payload: &[u8]| -> Result<String> {
            let (sha, _) = objects::put_bytes(db.paths(), payload)?;
            let path = objects::object_path(db.paths(), &sha)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
            }
            fs::OpenOptions::new()
                .write(true)
                .open(&path)?
                .set_modified(old_mtime)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o444))?;
            }
            db.conn.execute(
                "INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
                 VALUES (?1, ?2, 'image/jpeg', 'image', 'present', ?3)",
                params![sha, payload.len() as i64, old_ts],
            )?;
            Ok(sha)
        };

        // 1. Referenced blobs across all 8 reference sites must NEVER be pruned.
        let ref_att_blob = put_old(&mut db, b"ref-msg-attachment-blob")?;
        let ref_att_thumb = put_old(&mut db, b"ref-msg-attachment-thumb")?;
        let ref_avatar = put_old(&mut db, b"ref-contact-avatar")?;
        let ref_emoticon = put_old(&mut db, b"ref-emoticon-blob")?;
        let ref_art_html = put_old(&mut db, b"<html>article</html>")?;
        let ref_art_asset = put_old(&mut db, b"ref-article-asset")?;
        let ref_moment = put_old(&mut db, b"ref-moment-media")?;
        let ref_statement = put_old(&mut db, b"date,amount\n")?;

        db.conn.execute(
            "INSERT INTO contacts (handle, kind, avatar_sha256, updated_ms) VALUES ('wxid_a', 'person', ?1, 1)",
            [&ref_avatar],
        )?;
        db.conn.execute(
            "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, text, raw_json, updated_ms)
             VALUES ('m1', 'wxid_a', 'wxid_a', 3, 0, 100, 100, '', '', 1)",
            [],
        )?;
        let mid = db.conn.last_insert_rowid();
        db.conn.execute(
            "INSERT INTO message_attachments (message_id, slot, role, quality, blob_sha256, thumb_sha256)
             VALUES (?1, 'main', 'image', 'original', ?2, ?3)",
            params![mid, ref_att_blob, ref_att_thumb],
        )?;
        db.conn.execute(
            "INSERT INTO emoticons (md5, blob_sha256, updated_ms) VALUES ('00000000000000000000000000000001', ?1, 1)",
            [&ref_emoticon],
        )?;
        db.conn.execute(
            "INSERT INTO articles (canonical_key, publisher_id, canonical_url, title, html_sha256, capture_state, updated_ms)
             VALUES ('k1', 'gh_pub', 'https://mp.weixin.qq.com/s/k1', 't', ?1, 'complete', 1)",
            [&ref_art_html],
        )?;
        let aid = db.conn.last_insert_rowid();
        db.conn.execute(
            "INSERT INTO article_assets (article_id, url, blob_sha256) VALUES (?1, 'https://img/1', ?2)",
            params![aid, ref_art_asset],
        )?;
        db.conn.execute(
            "INSERT INTO moments (tid, author, posted_ts, text, raw_xml, updated_ms) VALUES ('t1', 'wxid_a', 100, 'hi', '', 1)",
            [],
        )?;
        let mom_id = db.conn.last_insert_rowid();
        db.conn.execute(
            "INSERT INTO moment_media (moment_id, idx, blob_sha256) VALUES (?1, 0, ?2)",
            params![mom_id, ref_moment],
        )?;
        db.conn.execute(
            "INSERT INTO statements (source, blob_sha256, imported_ms) VALUES ('csv', ?1, 1)",
            [&ref_statement],
        )?;

        // 2. Unreferenced old present orphan (with derivative + enrich_attempts + corrupt_blobs entry).
        let orphan_present = put_old(&mut db, b"orphan-superseded-mid-image-payload")?;
        let deriv_dir = db.paths().derivatives_dir().join(&orphan_present[..2]);
        fs::create_dir_all(&deriv_dir)?;
        let deriv_path = deriv_dir.join(format!("{orphan_present}.thumb-480.webp"));
        fs::write(&deriv_path, b"cached-thumb")?;
        db.conn.execute(
            "INSERT INTO enrich_attempts (kind, blob_sha256, outcome, model, attempted_ms)
             VALUES ('ocr', ?1, 'empty', 'test', 1)",
            [&orphan_present],
        )?;
        let mut st = db.load_local_state()?;
        st.corrupt_blobs.insert(orphan_present.clone());
        db.save_local_state(&st)?;

        // 3. Unreferenced old missing orphan (DB row only, no file on disk).
        let orphan_missing = objects::sha256_bytes(b"orphan-missing-row");
        db.conn.execute(
            "INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
             VALUES (?1, 999, 'image/jpeg', 'image', 'missing', ?2)",
            params![orphan_missing, old_ts],
        )?;

        // 4. Unreferenced RECENT blob (must be skipped by 24h min_age_secs!).
        let (orphan_recent, _) = objects::put_bytes(db.paths(), b"brand-new-in-flight-blob")?;
        db.conn.execute(
            "INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
             VALUES (?1, 24, 'image/jpeg', 'image', 'present', ?2)",
            params![orphan_recent, now_ms()],
        )?;

        // 5. Unreferenced PURGED tombstone (must NEVER be deleted!).
        let orphan_purged = put_old(&mut db, b"purged-tombstone-blob")?;
        db.purge_blob(&orphan_purged, "owner purge", false)?;

        // Dry run reports 2 eligible orphans, skips 1 recent, deletes nothing.
        let dry = db.prune_orphan_blobs(PruneOrphanBlobsOptions {
            min_age_secs: 86_400,
            limit: 0,
            dry_run: true,
        })?;
        assert_eq!(dry.candidates, 2);
        assert_eq!(dry.skipped_recent, 1);
        assert_eq!(dry.removed_blobs, 0);
        assert_eq!(dry.removed_files, 0);
        assert!(objects::object_path(db.paths(), &orphan_present)?.exists());

        // Live run with limit=1 removes only 1 orphan first, then second run removes the remaining 1.
        let live1 = db.prune_orphan_blobs(PruneOrphanBlobsOptions {
            min_age_secs: 86_400,
            limit: 1,
            dry_run: false,
        })?;
        assert_eq!(live1.removed_blobs, 1);
        assert_eq!(live1.skipped_recent, 1);

        let live2 = db.prune_orphan_blobs(PruneOrphanBlobsOptions {
            min_age_secs: 86_400,
            limit: 0,
            dry_run: false,
        })?;
        assert_eq!(live2.removed_blobs, 1);
        assert_eq!(live1.removed_files + live2.removed_files, 1);
        assert_eq!(
            live1.bytes_reclaimed + live2.bytes_reclaimed,
            b"orphan-superseded-mid-image-payload".len() as u64
        );

        // Physical file, derivative, enrich_attempts, and corrupt_blobs are all cleaned up.
        assert!(!objects::object_path(db.paths(), &orphan_present)?.exists());
        assert!(!deriv_path.exists());
        let enrich_left: i64 = db.conn.query_row(
            "SELECT COUNT(*) FROM enrich_attempts WHERE blob_sha256 = ?1",
            [&orphan_present],
            |r| r.get(0),
        )?;
        assert_eq!(enrich_left, 0);
        assert!(!db.load_local_state()?.corrupt_blobs.contains(&orphan_present));

        // Recent blob, purged tombstone, and all 8 referenced blobs remain intact!
        for keep in [
            &ref_att_blob,
            &ref_att_thumb,
            &ref_avatar,
            &ref_emoticon,
            &ref_art_html,
            &ref_art_asset,
            &ref_moment,
            &ref_statement,
            &orphan_recent,
            &orphan_purged,
        ] {
            let exists: i64 = db.conn.query_row(
                "SELECT COUNT(*) FROM blobs WHERE sha256 = ?1",
                [keep],
                |r| r.get(0),
            )?;
            assert_eq!(exists, 1, "expected blob {keep} to remain");
        }
        assert!(objects::object_path(db.paths(), &orphan_recent)?.exists());

        // Subsequent run with 24h window is a no-op (only skips the 1 recent blob).
        let noop = db.prune_orphan_blobs(PruneOrphanBlobsOptions::default())?;
        assert_eq!(noop.candidates, 0);
        assert_eq!(noop.removed_blobs, 0);
        assert_eq!(noop.skipped_recent, 1);
        Ok(())
    }

    #[test]
    fn migration_v15_to_v16_adds_last_error_code_and_article_url_index() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = ArchiveDb::init(tmp.path(), "wxid_me")?;

        // Fresh v16 DB already contains both the column and the index.
        let ver: i64 = db
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        assert_eq!(ver, EXTENSIONS_VERSION);
        assert_eq!(EXTENSIONS_VERSION, 16);

        let has_idx = |conn: &Connection| -> Result<bool> {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_articles_canonical_url')",
                [],
                |r| r.get(0),
            )?)
        };
        let has_col = |conn: &Connection| -> Result<bool> {
            let mut stmt = conn.prepare("PRAGMA table_info(maintenance_jobs)")?;
            let found = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .any(|c| c == "last_error_code");
            Ok(found)
        };
        assert!(has_idx(db.conn())?);
        assert!(has_col(db.conn())?);

        // Simulate a v15 archive without `maintenance_jobs.last_error_code` or `idx_articles_canonical_url`.
        db.conn().execute_batch(
            "DROP INDEX idx_articles_canonical_url;
             DROP TABLE maintenance_jobs;
             CREATE TABLE maintenance_jobs (
                 name             TEXT PRIMARY KEY,
                 last_started_ms  INTEGER,
                 last_finished_ms INTEGER,
                 last_error       TEXT,
                 run_count        INTEGER NOT NULL DEFAULT 0,
                 updated_ms       INTEGER NOT NULL
             ) STRICT;
             INSERT INTO maintenance_jobs (name, last_started_ms, last_finished_ms, last_error, run_count, updated_ms)
             VALUES ('enrich-ocr', 100, 200, 'old error', 3, 200);
             PRAGMA user_version = 15;",
        )?;
        drop(db);

        // A strictly read-only pre-v16 open must preserve existing v15 rows with `last_error_code = None`.
        let ro = ArchiveDb::open_readonly(tmp.path())?;
        let ro_jobs = ro.list_maintenance_jobs()?;
        assert_eq!(ro_jobs.len(), 1);
        assert_eq!(ro_jobs[0].name, "enrich-ocr");
        assert_eq!(ro_jobs[0].last_error.as_deref(), Some("old error"));
        assert_eq!(ro_jobs[0].last_error_code, None);
        assert_eq!(ro_jobs[0].run_count, 3);
        drop(ro);

        // Read-write open runs the v15 -> v16 migration automatically.
        let db = ArchiveDb::open(tmp.path())?;
        let migrated_ver: i64 = db
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        assert_eq!(migrated_ver, 16);
        assert!(has_idx(db.conn())?);
        assert!(has_col(db.conn())?);

        let jobs = db.list_maintenance_jobs()?;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "enrich-ocr");
        assert_eq!(jobs[0].last_error.as_deref(), Some("old error"));
        assert_eq!(jobs[0].last_error_code, None);
        assert_eq!(jobs[0].run_count, 3);

        // Round-trip `last_error_code` persistence and clearing to NULL.
        db.record_maintenance_job_finish(
            "enrich-ocr",
            300,
            400,
            Some("connect refused"),
            Some("service_unreachable"),
        )?;
        let jobs = db.list_maintenance_jobs()?;
        assert_eq!(jobs[0].last_error.as_deref(), Some("connect refused"));
        assert_eq!(
            jobs[0].last_error_code.as_deref(),
            Some("service_unreachable")
        );
        assert_eq!(jobs[0].run_count, 4);

        db.record_maintenance_job_finish("enrich-ocr", 500, 600, None, None)?;
        let jobs = db.list_maintenance_jobs()?;
        assert_eq!(jobs[0].last_error, None);
        assert_eq!(jobs[0].last_error_code, None);
        assert_eq!(jobs[0].run_count, 5);

        // Re-running v15 -> v16 when the column already exists must remain idempotent.
        db.conn().pragma_update(None, "user_version", 15)?;
        drop(db);
        let db = ArchiveDb::open(tmp.path())?;
        let ver_after: i64 = db
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        assert_eq!(ver_after, 16);
        assert!(has_idx(db.conn())?);
        Ok(())
    }

    #[test]
    fn hydrate_moment_articles_matches_canonical_key_url_fallback_and_skips_unmatched() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "wxid_me")?;

        let (purged_cover_sha, purged_cover_len) =
            objects::put_bytes(db.paths(), b"purged-cover-image")?;
        let (present_cover1_sha, present_cover1_len) =
            objects::put_bytes(db.paths(), b"present-cover-image-1")?;
        let (present_cover2_sha, present_cover2_len) =
            objects::put_bytes(db.paths(), b"present-cover-image-2")?;

        db.ingest_batch(&[
            IngestRecord::Blob(BlobInput {
                sha256: purged_cover_sha.clone(),
                bytes: Some(purged_cover_len),
                mime: Some("image/jpeg".into()),
                media_kind: Some("image".into()),
                ocr_text: None,
                transcript_text: None,
                transcript_segments_json: None,
                enrich_model: None,
            }),
            IngestRecord::Blob(BlobInput {
                sha256: present_cover1_sha.clone(),
                bytes: Some(present_cover1_len),
                mime: Some("image/jpeg".into()),
                media_kind: Some("image".into()),
                ocr_text: None,
                transcript_text: None,
                transcript_segments_json: None,
                enrich_model: None,
            }),
            IngestRecord::Blob(BlobInput {
                sha256: present_cover2_sha.clone(),
                bytes: Some(present_cover2_len),
                mime: Some("image/jpeg".into()),
                media_kind: Some("image".into()),
                ocr_text: None,
                transcript_text: None,
                transcript_segments_json: None,
                enrich_model: None,
            }),
            // Article 1: standard normalized canonical_key with a purged earlier asset and a present asset.
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:MzA1:100:1".into(),
                publisher_id: "gh_pub1".into(),
                publisher_name: Some("Pub 1".into()),
                title: Some("Normalized Key Article".into()),
                author: None,
                published_ts: Some(1_700_000_000),
                canonical_url: "https://mp.weixin.qq.com/s?__biz=MzA1&mid=100&idx=1&sn=abc".into(),
                capture_state: "complete".into(),
                html_sha256: None,
                body_text: "body 1".into(),
                assets: BTreeMap::from([
                    ("https://mmbiz.qpic.cn/0_purged.jpg".into(), purged_cover_sha.clone()),
                    ("https://mmbiz.qpic.cn/1_present.jpg".into(), present_cover1_sha.clone()),
                ]),
                force: false,
                ref_msg_key: None,
                ref_item_index: 0,
            }),
            // Article 2: custom/demo canonical_key requiring canonical_url fallback lookup.
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:demo:trail-1".into(),
                publisher_id: "gh_pub2".into(),
                publisher_name: Some("Pub 2".into()),
                title: Some("Demo Trail Article".into()),
                author: None,
                published_ts: Some(1_700_000_100),
                canonical_url: "https://mp.weixin.qq.com/s/demo-trail-1".into(),
                capture_state: "complete".into(),
                html_sha256: None,
                body_text: "body 2".into(),
                assets: BTreeMap::from([(
                    "https://mmbiz.qpic.cn/trail.jpg".into(),
                    present_cover2_sha.clone(),
                )]),
                force: false,
                ref_msg_key: None,
                ref_item_index: 0,
            }),
            // Article 3: pending article with zero assets.
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:s:pending-only".into(),
                publisher_id: "gh_pub3".into(),
                publisher_name: None,
                title: Some("Pending Article".into()),
                author: None,
                published_ts: None,
                canonical_url: "https://mp.weixin.qq.com/s/pending-only".into(),
                capture_state: "pending".into(),
                html_sha256: None,
                body_text: String::new(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: None,
                ref_item_index: 0,
            }),
        ])?;

        // Purge the alphabetically-first cover blob on Article 1 so hydration must skip it.
        db.purge_blob(&purged_cover_sha, "test purge", false)?;

        let art1_id: i64 = db.conn().query_row(
            "SELECT id FROM articles WHERE canonical_key = 'mp:MzA1:100:1'",
            [],
            |r| r.get(0),
        )?;
        let art2_id: i64 = db.conn().query_row(
            "SELECT id FROM articles WHERE canonical_key = 'mp:demo:trail-1'",
            [],
            |r| r.get(0),
        )?;
        let art3_id: i64 = db.conn().query_row(
            "SELECT id FROM articles WHERE canonical_key = 'mp:s:pending-only'",
            [],
            |r| r.get(0),
        )?;

        let mk_moment = |tid: &str, ts: i64, text: &str, link_url: Option<&str>| {
            IngestRecord::Moment(MomentInput {
                tid: tid.into(),
                author: "wxid_alice".into(),
                posted_ts: ts,
                text: text.into(),
                location: None,
                link_title: link_url.map(|_| format!("Title for {tid}")),
                link_url: link_url.map(str::to_string),
                media_json: None,
                likes_json: None,
                comments_json: None,
                raw_xml: "<TimelineObject/>".into(),
            })
        };

        db.ingest_batch(&[
            mk_moment(
                "mom_key",
                1_700_001_000,
                "sharedtrail key match",
                Some("http://mp.weixin.qq.com/s?idx=1&mid=100&__biz=MzA1&scene=0&mpshare=1"),
            ),
            mk_moment(
                "mom_url",
                1_700_001_100,
                "sharedtrail url fallback",
                Some("https://mp.weixin.qq.com/s/demo-trail-1?scene=0"),
            ),
            mk_moment(
                "mom_pending",
                1_700_001_200,
                "sharedtrail pending article",
                Some("https://mp.weixin.qq.com/s/pending-only"),
            ),
            mk_moment(
                "mom_unmatched",
                1_700_001_300,
                "sharedtrail external unarchived",
                Some("https://example.com/not-archived"),
            ),
            mk_moment(
                "mom_malformed",
                1_700_001_400,
                "sharedtrail bad scheme",
                Some("javascript:alert(1)"),
            ),
            mk_moment("mom_plain", 1_700_001_500, "sharedtrail no link", None),
        ])?;

        let check_map = |rows: &[MomentRow]| {
            let by_tid: HashMap<&str, &MomentRow> =
                rows.iter().map(|r| (r.tid.as_str(), r)).collect();
            let r_key = by_tid["mom_key"];
            assert_eq!(r_key.article_id, Some(art1_id));
            assert_eq!(
                r_key.cover_sha256.as_deref(),
                Some(present_cover1_sha.as_str()),
                "must skip purged cover asset and pick present cover"
            );

            let r_url = by_tid["mom_url"];
            assert_eq!(r_url.article_id, Some(art2_id));
            assert_eq!(
                r_url.cover_sha256.as_deref(),
                Some(present_cover2_sha.as_str())
            );

            let r_pending = by_tid["mom_pending"];
            assert_eq!(r_pending.article_id, Some(art3_id));
            assert_eq!(r_pending.cover_sha256, None);

            for tid in ["mom_unmatched", "mom_malformed", "mom_plain"] {
                let r = by_tid[tid];
                assert_eq!(r.article_id, None, "unexpected article_id for {tid}");
                assert_eq!(r.cover_sha256, None, "unexpected cover_sha256 for {tid}");
            }
        };

        // 1. Feed listing (`list_moments` -> `query_moments_sql`).
        let listed = db.list_moments(None, 20)?;
        assert_eq!(listed.len(), 6);
        check_map(&listed);

        // 2. Context around anchor (`moment_context`).
        let mom_url_id = listed.iter().find(|m| m.tid == "mom_url").unwrap().id;
        let ctx = db.moment_context(mom_url_id, 5, 5)?;
        check_map(&ctx);

        // 3. FTS5 search (`search::search_moments_query`).
        let fts_res = crate::search::search_moments_query(
            &db,
            &crate::search::MomentSearchQuery {
                text: "sharedtrail".into(),
                limit: 20,
                ..Default::default()
            },
        )?;
        assert_eq!(fts_res.total, 6);
        check_map(&fts_res.hits);

        // 4. ID-batch hydration (`search::hydrate_moments_by_ids`, used by hybrid RRF search).
        let ids: Vec<i64> = listed.iter().map(|m| m.id).collect();
        let hydrated = crate::search::hydrate_moments_by_ids(&db, &ids)?;
        check_map(&hydrated);
        Ok(())
    }

    #[test]
    fn list_solitaires_resolves_message_id_scoring_xml_fallback_and_guards() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "wxid_me")?;

        let add_msg = |db: &mut ArchiveDb,
                       key: &str,
                       room_id: &str,
                       msg_type: i64,
                       sub_type: i64,
                       sent_ts: i64,
                       sort_seq: i64,
                       recalled: bool,
                       text: &str|
         -> Result<i64> {
            db.ingest_batch(&[IngestRecord::Message(MessageInput {
                msg_key: key.into(),
                source_key: None,
                room_id: room_id.into(),
                sender: "wxid_alice".into(),
                server_id: Some(sort_seq),
                msg_type,
                sub_type,
                sent_ts,
                sort_seq,
                outgoing: false,
                recalled,
                text: text.into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: Vec::new(),
            })])?;
            let id: i64 = db.conn().query_row(
                "SELECT id FROM messages WHERE msg_key = ?1",
                [key],
                |r| r.get(0),
            )?;
            Ok(id)
        };

        // Room 1 (`hike@chatroom`): Pass 1 ranking with recalled msg, earlier partial rev, and full rev.
        let _hike_early = add_msg(
            &mut db,
            "srv:hike:1",
            "hike@chatroom",
            1,
            0,
            1_700_000_100,
            1,
            false,
            "#接龙\n周日北高峰清晨看日出\n\n1. 林知夏（带急救包）",
        )?;
        let hike_best = add_msg(
            &mut db,
            "srv:hike:2",
            "hike@chatroom",
            1,
            0,
            1_700_000_500,
            2,
            false,
            "#接龙\n周日北高峰清晨看日出\n\n1. 林知夏（带急救包）\n2. 陈一舟（带热姜茶）\n3. 王可（带备用头灯）",
        )?;
        let _hike_recalled = add_msg(
            &mut db,
            "srv:hike:3",
            "hike@chatroom",
            1,
            0,
            1_700_000_500,
            3,
            true,
            "#接龙\n周日北高峰清晨看日出\n\n1. 林知夏（带急救包）\n2. 陈一舟（带热姜茶）\n3. 王可（带备用头灯）",
        )?;

        // Room 2 (`xml@chatroom`): raw `<solitaire>` XML content + Pass 2 drifted timestamp (>1h).
        let xml_msg = add_msg(
            &mut db,
            "srv:xml:1",
            "xml@chatroom",
            1,
            0,
            1_700_010_000,
            1,
            false,
            "#接龙\n周五团建报名\n\n1. 杭帮菜馆\n2. 潮汕牛肉火锅",
        )?;
        let raw_xml_content = "<solitaire><content><i><c>杭帮菜馆</c></i><i><u>wxid_bob</u></i><i><c>潮汕牛肉火锅</c></i></content></solitaire>";

        // Room 3 (`appmsg@chatroom`): appmsg sub_type 53 `#Group Note` + NULL active_ts (Pass 2b).
        let appmsg_id = add_msg(
            &mut db,
            "srv:appmsg:1",
            "appmsg@chatroom",
            49,
            53,
            1_700_020_000,
            1,
            false,
            "[卡片] #Group Note\nFriday Dinner RSVP\n1. Alice\n2. Bob",
        )?;

        // Ingest solitaires covering all cases + false-positive guard + orphan room_id=None.
        db.ingest_batch(&[
            // Solitaire 1: macOS header/title quirk (`title = "#接龙"`, `header = "#接龙\n周日北高峰清晨看日出"`),
            // millisecond active_ts to verify >10_000_000_000 normalization.
            IngestRecord::Solitaire(SolitaireInput {
                sid: "sol_hike".into(),
                room_id: Some("hike@chatroom".into()),
                title: Some("#接龙".into()),
                header: Some("#接龙\n周日北高峰清晨看日出".into()),
                footer: None,
                content: "1. 林知夏（带急救包）\n2. 陈一舟（带热姜茶）\n3. 王可（带备用头灯）"
                    .into(),
                active_ts: Some(1_700_000_500_000),
            }),
            // Solitaire 2: unrelated solitaire in `hike@chatroom` whose message was never archived
            // (active_ts 120s away from hike_best -> must NOT false-match hike_best!).
            IngestRecord::Solitaire(SolitaireInput {
                sid: "sol_unrelated".into(),
                room_id: Some("hike@chatroom".into()),
                title: Some("周三读书会书单".into()),
                header: Some("#接龙\n周三读书会书单".into()),
                footer: None,
                content: "1. 置身事内\n2. 乡土中国".into(),
                active_ts: Some(1_700_000_620),
            }),
            // Solitaire 3: raw XML content + active_ts drifted 2 hours later (hits Pass 2a).
            IngestRecord::Solitaire(SolitaireInput {
                sid: "sol_xml".into(),
                room_id: Some("xml@chatroom".into()),
                title: Some("#接龙".into()),
                header: Some("#接龙".into()),
                footer: None,
                content: raw_xml_content.into(),
                active_ts: Some(1_700_017_200),
            }),
            // Solitaire 4: appmsg #Group Note with NULL active_ts (hits Pass 2b).
            IngestRecord::Solitaire(SolitaireInput {
                sid: "sol_appmsg".into(),
                room_id: Some("appmsg@chatroom".into()),
                title: Some("Friday Dinner RSVP".into()),
                header: Some("#Group Note\nFriday Dinner RSVP".into()),
                footer: None,
                content: "1. Alice\n2. Bob".into(),
                active_ts: None,
            }),
            // Solitaire 5: orphaned solitaire without room_id.
            IngestRecord::Solitaire(SolitaireInput {
                sid: "sol_orphan".into(),
                room_id: None,
                title: Some("Orphan".into()),
                header: None,
                footer: None,
                content: "1. Nobody".into(),
                active_ts: Some(1_700_000_500),
            }),
        ])?;

        let rows = db.list_solitaires_filtered(None, 20)?;
        let by_sid: HashMap<&str, &SolitaireRow> =
            rows.iter().map(|r| (r.sid.as_str(), r)).collect();

        assert_eq!(by_sid["sol_hike"].message_id, Some(hike_best));
        assert_eq!(
            by_sid["sol_unrelated"].message_id, None,
            "unrelated solitaire in same room must not false-match another solitaire message"
        );
        assert_eq!(by_sid["sol_xml"].message_id, Some(xml_msg));
        assert_eq!(
            by_sid["sol_xml"].content, raw_xml_content,
            "list_solitaires_filtered must not mutate raw XML content"
        );
        assert_eq!(by_sid["sol_appmsg"].message_id, Some(appmsg_id));
        assert_eq!(by_sid["sol_orphan"].message_id, None);

        // Verify room-filtered call returns the same resolved message_id.
        let filtered = db.list_solitaires_filtered(Some("hike@chatroom"), 10)?;
        assert_eq!(filtered.len(), 2);
        let f_hike = filtered.iter().find(|r| r.sid == "sol_hike").unwrap();
        assert_eq!(f_hike.message_id, Some(hike_best));
        Ok(())
    }
}
