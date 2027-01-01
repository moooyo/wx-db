use anyhow::Result;
use serde_json::{json, Value};
use wx_db::{db::ArchiveDb, web};

#[tokio::test]
async fn moment_notifications_count_only_and_cursor_pages() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = ArchiveDb::init(tmp.path(), "test")?;
    db.conn().execute_batch(
        "INSERT INTO moment_notifications (local_id, ts, updated_ms)
         VALUES (1, 100, 0), (2, 200, 0), (3, 200, 0);",
    )?;
    drop(db);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/api/moment-notifications", listener.local_addr()?);
    let router = web::build_router(tmp.path().to_path_buf())?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = reqwest::Client::new();

    let count: Value = client
        .get(&url)
        .query(&[("limit", 0)])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(count["total"], 3);
    assert_eq!(count["items"], json!([]));
    assert!(count["next_cursor"].is_null());

    let first: Value = client
        .get(&url)
        .query(&[("limit", 1)])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(first["total"], 3);
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(first["items"][0]["local_id"], 3);

    let cursor = first["next_cursor"].as_str().expect("next page cursor");
    let next: Value = client
        .get(&url)
        .query(&[("cursor", cursor), ("limit", "50")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(next["total"], 3);
    assert_eq!(next["items"].as_array().unwrap().len(), 2);
    assert_eq!(next["items"][0]["local_id"], 2);
    assert_eq!(next["items"][1]["local_id"], 1);
    assert!(next["next_cursor"].is_null());
    Ok(())
}

#[tokio::test]
async fn handoff_section8_calendar_moments_stats_tag_search_and_covers() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "wxid_me")?;
    // Seed contacts, messages, moments, article + asset cover, tags, and a transfer.
    db.conn().execute_batch(
        "INSERT INTO contacts (handle, kind, nickname, updated_ms)
         VALUES ('wxid_me', 'person', 'Me', 1),
                ('wxid_alice', 'person', 'Alice', 1),
                ('gh_pub', 'biz', 'Pub', 1);
         INSERT INTO messages (id, msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
         VALUES (1, 'k1', 'wxid_alice', 'wxid_me', 1, 0, 1766534400, 1, 1, 0, 'budget plan', '{}', 1),
                (2, 'k2', 'wxid_alice', 'wxid_alice', 1, 0, 1766620800, 1, 0, 0, 'trip notes', '{}', 1);
         INSERT INTO moments (id, tid, author, posted_ts, text, raw_xml, updated_ms)
         VALUES (10, 't1', 'wxid_me', 1766534400, 'my post about coffee', '', 1),
                (11, 't2', 'wxid_alice', 1764000000, 'alice post', '', 1);
         INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
         VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 12, 'image/jpeg', 'image', 'present', 1);
         INSERT INTO articles (id, canonical_key, canonical_url, publisher_id, publisher_name, title, published_ts, capture_state, body_text, updated_ms)
         VALUES (20, 'art1', 'https://mp.weixin.qq.com/s/1', 'gh_pub', 'Pub', 'Guide', 1766534400, 'complete', 'offline guide text', 1);
         INSERT INTO article_assets (article_id, url, blob_sha256)
         VALUES (20, 'https://img.example/cover.jpg', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa');
         INSERT INTO entity_tags (entity_kind, entity_id, tag)
         VALUES ('message', 1, 'trip'), ('moment', 10, 'trip'), ('article', 20, 'trip');
         INSERT INTO transfers (transfer_id, kind, room_id, payer, receiver, status_code, begin_ts, updated_ms)
         VALUES ('tr1', 'transfer', 'wxid_alice', 'wxid_me', 'wxid_alice', 3, 1766534400, 1);",
    )?;
    wx_db::search::rebuild(&mut db)?;
    drop(db);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let router = web::build_router(tmp.path().to_path_buf())?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = reqwest::Client::new();

    // 1. /api/rooms/{room_id}/calendar
    let cal: Value = client
        .get(format!("{base}/api/rooms/wxid_alice/calendar"))
        .query(&[("year", "2025"), ("tz", "480")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(cal["months"]["2025-12"], 2);
    assert_eq!(cal["days"]["2025-12-24"], 1);
    assert_eq!(cal["days"]["2025-12-25"], 1);

    // 2. DM /api/rooms/{room_id}/members includes peer + self
    let members: Value = client
        .get(format!("{base}/api/rooms/wxid_alice/members"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(members.as_array().unwrap().len(), 2);

    // 3. /api/moments/stats & author=self
    let mstats: Value = client
        .get(format!("{base}/api/moments/stats"))
        .query(&[("author", "self"), ("tz", "480")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(mstats["months"]["2025-12"], 1);
    assert_eq!(mstats["authors"].as_array().unwrap().len(), 2);

    let self_moments: Value = client
        .get(format!("{base}/api/moments"))
        .query(&[("author", "self")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(self_moments.as_array().unwrap().len(), 1);
    assert_eq!(self_moments[0]["id"], 10);

    // 4. Tag search across overview & articles cover_sha256
    let ov: Value = client
        .get(format!("{base}/api/search/overview"))
        .query(&[("tag", "trip")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(ov["counts"]["messages"], 1);
    assert_eq!(ov["counts"]["moments"], 1);
    assert_eq!(ov["counts"]["articles"], 1);
    assert_eq!(ov["counts"]["contacts"], 0);
    assert_eq!(
        ov["articles"]["hits"][0]["cover_sha256"],
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );

    // 5. Transfers by_month
    let tr: Value = client
        .get(format!("{base}/api/transfers"))
        .query(&[("kind", "transfer"), ("tz", "480")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(tr["summary"]["by_month"]["2025-12"]["out_count"], 1);

    // 6. Article search month_facets works for unfiltered (state=None) and state=todo queries
    let art_q: Value = client
        .get(format!("{base}/api/articles/search"))
        .query(&[("q", "Guide")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(art_q["month_facets"]["2025-12"], 1);

    // 7. Overview search zeroes out non-chat domains when a chat-only filter (room) is active
    let scoped_ov: Value = client
        .get(format!("{base}/api/search/overview"))
        .query(&[("q", "Guide"), ("room", "wxid_alice")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(scoped_ov["counts"]["articles"], 0);
    assert_eq!(scoped_ov["counts"]["moments"], 0);
    assert_eq!(scoped_ov["counts"]["contacts"], 0);
    assert_eq!(scoped_ov["counts"]["ledger"], 0);

    Ok(())
}

#[tokio::test]
async fn moments_hydrate_article_id_and_cover_sha256() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "wxid_me")?;
    let cover_a = "a".repeat(64);
    let cover_b = "b".repeat(64);
    let cover_purged = "c".repeat(64);

    db.conn().execute_batch(&format!(
        "INSERT INTO contacts (handle, kind, nickname, updated_ms)
         VALUES ('wxid_me', 'person', 'Me', 1),
                ('wxid_alice', 'person', 'Alice', 1),
                ('gh_pub', 'biz', 'Pub', 1);
         INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
         VALUES ('{cover_a}', 100, 'image/jpeg', 'image', 'present', 1),
                ('{cover_b}', 120, 'image/jpeg', 'image', 'present', 1),
                ('{cover_purged}', 90, 'image/jpeg', 'image', 'purged', 1);
         INSERT INTO articles (id, canonical_key, canonical_url, publisher_id, publisher_name, title, published_ts, capture_state, body_text, updated_ms)
         VALUES (101, 'mp:MjM5OTAw:2650001:1', 'https://mp.weixin.qq.com/s?__biz=MjM5OTAw&mid=2650001&idx=1&sn=origsn', 'gh_pub', 'Pub', 'Variant Article', 1766534400, 'complete', 'body 1', 1),
                (102, 'mp:demo:exact-fallback', 'https://mp.weixin.qq.com/s/demo-exact-slug', 'gh_pub', 'Pub', 'Exact URL Article', 1766534300, 'complete', 'body 2', 1),
                (103, 'mp:s:no-cover-slug', 'https://mp.weixin.qq.com/s/no-cover-slug', 'gh_pub', 'Pub', 'Purged Cover Article', 1766534200, 'pending', '', 1);
         INSERT INTO article_assets (article_id, url, blob_sha256)
         VALUES (101, 'https://img.example/01_cover.jpg', '{cover_a}'),
                (101, 'https://img.example/02_body.jpg', '{cover_b}'),
                (102, 'https://img.example/exact.jpg', '{cover_b}'),
                (103, 'https://img.example/purged.jpg', '{cover_purged}');
         INSERT INTO moments (id, tid, author, posted_ts, text, link_title, link_url, raw_xml, updated_ms)
         VALUES (1, 'm_variant', 'wxid_alice', 1766534400, 'morning hike variant link', 'Variant Article',
                 'http://mp.weixin.qq.com/s?scene=0&idx=1&mid=2650001&__biz=MjM5OTAw&sn=othersn&mpshare=1', '', 1),
                (2, 'm_exact', 'wxid_me', 1766534300, 'morning hike exact url', 'Exact URL Article',
                 'https://mp.weixin.qq.com/s/demo-exact-slug', '', 1),
                (3, 'm_nocover', 'wxid_me', 1766534200, 'morning hike pending article', 'Purged Cover Article',
                 'https://mp.weixin.qq.com/s/no-cover-slug', '', 1),
                (4, 'm_unarchived', 'wxid_alice', 1766534100, 'morning hike external link', 'External',
                 'https://mp.weixin.qq.com/s/not-in-archive', '', 1),
                (5, 'm_plain', 'wxid_me', 1766534000, 'morning hike plain text', NULL, NULL, '', 1);
         INSERT INTO entity_tags (entity_kind, entity_id, tag)
         VALUES ('moment', 1, 'trail'), ('moment', 2, 'trail'), ('moment', 4, 'trail');"
    ))?;
    wx_db::search::rebuild(&mut db)?;
    drop(db);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let router = web::build_router(tmp.path().to_path_buf())?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = reqwest::Client::new();

    let assert_hydrated = |items: &[Value]| {
        let by_id = |id: i64| -> &Value {
            items
                .iter()
                .find(|v| v["id"].as_i64() == Some(id))
                .expect("expected moment id in response")
        };

        let m1 = by_id(1);
        assert_eq!(m1["article_id"], 101);
        assert_eq!(m1["cover_sha256"], cover_a);

        let m2 = by_id(2);
        assert_eq!(m2["article_id"], 102);
        assert_eq!(m2["cover_sha256"], cover_b);

        let m3 = by_id(3);
        assert_eq!(m3["article_id"], 103);
        assert!(m3.get("cover_sha256").is_none());

        let m4 = by_id(4);
        assert!(m4.get("article_id").is_none());
        assert!(m4.get("cover_sha256").is_none());

        let m5 = by_id(5);
        assert!(m5.get("article_id").is_none());
        assert!(m5.get("cover_sha256").is_none());
    };

    // 1. GET /api/moments feed
    let feed: Value = client
        .get(format!("{base}/api/moments"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let feed_items = feed.as_array().expect("moments feed array");
    assert_eq!(feed_items.len(), 5);
    assert_hydrated(feed_items);

    // 2. GET /api/moments/search with FTS query
    let fts: Value = client
        .get(format!("{base}/api/moments/search"))
        .query(&[("q", "morning")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(fts["total"], 5);
    let fts_hits = fts["hits"].as_array().expect("fts hits array");
    assert_eq!(fts_hits.len(), 5);
    assert_hydrated(fts_hits);

    // 3. GET /api/moments/search filter-only branch (empty q + tag)
    let tagged: Value = client
        .get(format!("{base}/api/moments/search"))
        .query(&[("tag", "trail")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(tagged["total"], 3);
    let tagged_hits = tagged["hits"].as_array().expect("tagged hits array");
    assert_eq!(tagged_hits.len(), 3);
    assert_eq!(tagged_hits[0]["id"], 1);
    assert_eq!(tagged_hits[0]["article_id"], 101);
    assert_eq!(tagged_hits[0]["cover_sha256"], cover_a);
    assert_eq!(tagged_hits[1]["id"], 2);
    assert_eq!(tagged_hits[1]["article_id"], 102);
    assert_eq!(tagged_hits[1]["cover_sha256"], cover_b);
    assert_eq!(tagged_hits[2]["id"], 4);
    assert!(tagged_hits[2].get("article_id").is_none());
    assert!(tagged_hits[2].get("cover_sha256").is_none());

    // 4. GET /api/moments/search filter-only branch (empty q + author)
    let by_author: Value = client
        .get(format!("{base}/api/moments/search"))
        .query(&[("author", "wxid_alice")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(by_author["total"], 2);
    let author_hits = by_author["hits"].as_array().expect("author hits array");
    assert_eq!(author_hits[0]["id"], 1);
    assert_eq!(author_hits[0]["article_id"], 101);
    assert_eq!(author_hits[0]["cover_sha256"], cover_a);
    assert_eq!(author_hits[1]["id"], 4);
    assert!(author_hits[1].get("article_id").is_none());
    assert!(author_hits[1].get("cover_sha256").is_none());

    Ok(())
}

#[tokio::test]
async fn solitaires_resolve_matching_message_id_and_omit_when_absent() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db = ArchiveDb::init(tmp.path(), "wxid_me")?;
    db.conn().execute_batch(
        "INSERT INTO contacts (handle, kind, nickname, updated_ms)
         VALUES ('wxid_me', 'person', 'Me', 1),
                ('wxid_alice', 'person', 'Alice', 1),
                ('room_a@chatroom', 'group', 'Hike Group', 1),
                ('room_b@chatroom', 'group', 'Design Group', 1);
         INSERT INTO messages (id, msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
         VALUES (10, 'ka10', 'room_a@chatroom', 'wxid_alice', 1, 0, 1766534400, 1, 0, 0, '#接龙\n周日爬山报名\n\n1. Alice', '{}', 1),
                (11, 'ka11', 'room_a@chatroom', 'wxid_me', 1, 0, 1766534460, 2, 1, 0, '#接龙\n周日爬山报名\n\n1. Alice\n2. Bob', '{}', 1),
                (12, 'ka12', 'room_a@chatroom', 'wxid_me', 1, 0, 1766534460, 3, 1, 1, '#接龙\n周日爬山报名\n\n1. Alice\n2. Bob', '{}', 1),
                (20, 'kb20', 'room_b@chatroom', 'wxid_alice', 49, 53, 1766530000, 1, 0, 0, '[卡片] #接龙\n周四团建聚餐\n1. 杭帮菜\n2. Me', '{}', 1),
                (21, 'kb21', 'room_b@chatroom', 'wxid_me', 1, 0, 1766541000, 2, 1, 0, 'ordinary group message', '{}', 1);
         INSERT INTO solitaires (sid, room_id, title, header, footer, content, active_ts, updated_ms)
         VALUES ('sol_matched', 'room_a@chatroom', '#接龙', '#接龙\n周日爬山报名', NULL,
                 '1. Alice\n2. Bob', 1766534460, 1),
                ('sol_appmsg_xml', 'room_b@chatroom', '周四团建聚餐', '#接龙\n周四团建聚餐', NULL,
                 '<solitaire><content><i><c>杭帮菜</c><u>wxid_alice</u></i><i><c></c><u>wxid_me</u></i></content></solitaire>',
                 1766540000, 1),
                ('sol_unmatched_same_room', 'room_a@chatroom', '不存在的接龙主题', '#接龙\n不存在的接龙主题', NULL,
                 '1. 无人报名', 1766600000, 1),
                ('sol_orphan', NULL, '孤立接龙', NULL, NULL, '1. 测试', 1766500000, 1);",
    )?;
    drop(db);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let router = web::build_router(tmp.path().to_path_buf())?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = reqwest::Client::new();

    // 1. Unfiltered GET /api/solitaires
    let all: Value = client
        .get(format!("{base}/api/solitaires"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let items = all.as_array().expect("solitaires array");
    assert_eq!(items.len(), 4);

    let by_sid = |sid: &str| -> &Value {
        items
            .iter()
            .find(|v| v["sid"].as_str() == Some(sid))
            .expect("expected solitaire sid")
    };

    // Prefers latest non-recalled full revision (id 11 over earlier id 10 and recalled id 12).
    assert_eq!(by_sid("sol_matched")["message_id"], 11);

    // Matches appmsg (49,53) solitaire via bounded backward scan and resolves XML handles in content.
    let xml_sol = by_sid("sol_appmsg_xml");
    assert_eq!(xml_sol["message_id"], 20);
    assert_eq!(xml_sol["content"], "1. 杭帮菜\n2. Me");

    // Unrelated solitaire in a room with other solitaire messages must not false-match.
    assert!(by_sid("sol_unmatched_same_room").get("message_id").is_none());

    // Orphaned solitaire without room_id omits message_id.
    assert!(by_sid("sol_orphan").get("message_id").is_none());

    // 2. Room-filtered GET /api/solitaires?room=room_a@chatroom
    let room_a: Value = client
        .get(format!("{base}/api/solitaires"))
        .query(&[("room", "room_a@chatroom")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let room_a_items = room_a.as_array().expect("room_a solitaires array");
    assert_eq!(room_a_items.len(), 2);
    assert_eq!(
        room_a_items
            .iter()
            .find(|v| v["sid"] == "sol_matched")
            .unwrap()["message_id"],
        11
    );
    assert!(room_a_items
        .iter()
        .find(|v| v["sid"] == "sol_unmatched_same_room")
        .unwrap()
        .get("message_id")
        .is_none());

    Ok(())
}
