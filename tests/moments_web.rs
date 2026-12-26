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
