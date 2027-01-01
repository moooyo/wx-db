use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};

use anyhow::Result;
use axum::{
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use wx_db::{
    articles::{
        fetch::{self, FetchPolicy},
        import, render,
    },
    db::{
        ArchiveDb, ArticleInput, AttachmentInput, ContactInput, EmoticonInput,
        EmoticonPackageInput, FriendRequestInput, IngestRecord, MessageInput, MomentInput,
        MomentNotificationInput, RoomMembersInput, SolitaireInput, TransferInput,
    },
    emoticons::{self as em_fetch, EmoticonFetchPolicy},
    enrich::{self, EnrichOptions},
    objects, search, web,
};

fn minimal_png() -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
    buf.into_inner()
}

#[tokio::test]
async fn article_fetcher_mhtml_enrich_and_web_end_to_end() -> Result<()> {
    let img_online = Arc::new(AtomicBool::new(false));
    let png = minimal_png();

    // 1. Spin up local mock HTTP server for article pages + illustration + enrich OCR/Whisper endpoint.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let base = format!("http://{addr}");

    let base_clone = base.clone();
    let page_requests = Arc::new(AtomicUsize::new(0));
    let counted_pages = Arc::clone(&page_requests);
    let img_flag = Arc::clone(&img_online);
    let png_clone = png.clone();
    let mock_app = Router::new()
        .route(
            "/article-ok",
            get(move || {
                counted_pages.fetch_add(1, Ordering::SeqCst);
                let img_url = format!("{base_clone}/img1.png");
                async move {
                    format!(
                        r#"<!DOCTYPE html><html><head><title>Offline Post</title></head><body>
                        <div id="js_article" class="rich_media">
                          <h1 id="activity-name">离线公众号测试文章</h1>
                          <div id="meta_content"><span id="js_author_name">Lin</span><a id="js_name">Signal Desk</a></div>
                          <div id="js_content" class="rich_media_content">
                            <p>这是一篇用于测试离线固化的完整正文，包含关键内容。</p>
                            <p><img data-src="{img_url}"></p>
                          </div>
                          <div id="js_verify" hidden></div>
                        </div></body></html>"#
                    )
                }
            }),
        )
        .route(
            "/img1.png",
            get(move |State(flag): State<Arc<AtomicBool>>| {
                let bytes = png_clone.clone();
                async move {
                    if flag.load(Ordering::SeqCst) {
                        (StatusCode::OK, [("content-type", "image/png")], bytes).into_response()
                    } else {
                        (StatusCode::SERVICE_UNAVAILABLE, "try later").into_response()
                    }
                }
            }),
        )
        .route(
            "/article-unsupported",
            get(|| async {
                r#"<!DOCTYPE html><html><body><main>Unknown template</main>
                <script>const challengeTemplate = "环境异常 wappoc_appmsgcaptcha";</script></body></html>"#
            }),
        )
        .route(
            "/article-captcha",
            get(|| async {
                r#"<!DOCTYPE html><html><head><title>环境异常</title></head>
                <body><div id="js_verify" class="weui-msg"><h2 class="weui-msg__title">环境异常</h2><p class="weui-msg__desc">当前环境异常，完成验证后即可继续访问</p></div></body></html>"#
            }),
        )
        .route(
            "/article-deleted",
            get(|| async {
                r#"<!DOCTYPE html><html><head><title>提示</title></head>
                <body><div class="weui-msg"><h2 class="weui-msg__title">该内容已被发布者删除</h2></div></body></html>"#
            }),
        )
        .route(
            "/mock-ocr",
            post(|| async {
                Json(serde_json::json!({
                    "text": "会议纪要 发票金额 520元"
                }))
            }),
        )
        .with_state(img_flag);

    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });

    // 2. Initialize archive and seed pending articles and an image message for enrichment.
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "owner")?;
    let (img_sha, img_len) = objects::put_bytes(db.paths(), &png)?;

    db.ingest_batch(&[
        IngestRecord::Contact(ContactInput {
            handle: "wxid_u1".into(),
            kind: "person".into(),
            nickname: Some("小一".into()),
            remark: Some("陈一".into()),
            avatar_sha256: Some(img_sha.clone()),
            ..Default::default()
        }),
        IngestRecord::Contact(ContactInput {
            handle: "room_a".into(),
            kind: "group".into(),
            nickname: Some("核心讨论群".into()),
            avatar_sha256: Some(img_sha.clone()),
            announcement: Some("欢迎新人".into()),
            owner: Some("wxid_u1".into()),
            ..Default::default()
        }),
        IngestRecord::RoomMembers(RoomMembersInput {
            room_id: "room_a".into(),
            members: vec![("wxid_u1".into(), Some("群主一".into()))],
        }),
        IngestRecord::EmoticonPackage(EmoticonPackageInput {
            package_id: "pkg_demo".into(),
            name: Some("测试套包".into()),
            author: None,
            introduction: None,
            copyright: None,
            icon_url: None,
            panel_url: None,
            install_ts: Some(1_700_000_000),
        }),
        IngestRecord::Emoticon(EmoticonInput {
            md5: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            package_id: Some("pkg_demo".into()),
            caption: Some("点赞".into()),
            emoticon_type: Some(1),
            blob_sha256: None,
            cdn_url: Some(format!("{base}/img1.png")),
            thumb_url: None,
            encrypt_url: None,
            aes_key: None,
        }),
        IngestRecord::Solitaire(SolitaireInput {
            sid: "s_1".into(),
            room_id: Some("room_a".into()),
            title: Some("接龙测试".into()),
            header: None,
            footer: None,
            content: "1. 陈一".into(),
            active_ts: Some(1_700_000_850),
        }),
        IngestRecord::FriendRequest(FriendRequestInput {
            username: "wxid_u1".into(),
            req_type: Some(1),
            ts: 1_700_000_100,
            content: Some("请通过".into()),
            is_sender: false,
            scene: Some(3),
            remark: None,
            labels_json: None,
        }),
        IngestRecord::MomentNotification(MomentNotificationInput {
            local_id: 12,
            feed_id: Some("99001".into()),
            notif_type: Some(1),
            ts: 1_700_000_920,
            from_user: Some("wxid_u1".into()),
            from_nick: Some("小一".into()),
            to_user: None,
            to_nick: None,
            content: None,
        }),
        IngestRecord::Moment(MomentInput {
            tid: "99001".into(),
            author: "wxid_u1".into(),
            posted_ts: 1_700_000_900,
            text: "今天发布新版离线归档".into(),
            location: Some("上海".into()),
            link_title: None,
            link_url: None,
            media_json: Some(
                serde_json::json!([{"kind":"image","blob_sha256":img_sha}]).to_string(),
            ),
            likes_json: Some(
                serde_json::json!([{"username":"wxid_u1","nickname":"小一"}]).to_string(),
            ),
            comments_json: Some(
                serde_json::json!([{"username":"wxid_u1","nickname":"小一","content":"太稳了","ts":1700000910}])
                    .to_string(),
            ),
            raw_xml: "<TimelineObject/>".into(),
        }),
        IngestRecord::Transfer(TransferInput {
            transfer_id: "t_99".into(),
            kind: "red_envelope".into(),
            room_id: Some("room_a".into()),
            payer: Some("wxid_u1".into()),
            receiver: None,
            server_id: Some(99),
            status_code: Some(4),
            begin_ts: Some(1_700_000_800),
            modified_ts: None,
            raw_json: None,
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:test:1:1".into(),
            publisher_id: "gh_desk".into(),
            publisher_name: Some("Signal Desk".into()),
            title: None,
            author: None,
            published_ts: Some(1_700_000_000),
            canonical_url: format!("{base}/article-ok"),
            capture_state: "pending".into(),
            html_sha256: None,
            body_text: String::new(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:test:2:1".into(),
            publisher_id: "gh_desk".into(),
            publisher_name: None,
            title: None,
            author: None,
            published_ts: Some(1_700_000_001),
            canonical_url: format!("http://localhost:{}/article-captcha", addr.port()),
            capture_state: "pending".into(),
            html_sha256: None,
            body_text: String::new(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:test:3:1".into(),
            publisher_id: "gh_desk".into(),
            publisher_name: None,
            title: None,
            author: None,
            published_ts: Some(1_700_000_002),
            canonical_url: format!("{base}/article-deleted"),
            capture_state: "pending".into(),
            html_sha256: None,
            body_text: String::new(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:test:4:1".into(),
            publisher_id: "gh_desk".into(),
            publisher_name: None,
            title: None,
            author: None,
            published_ts: Some(1_700_000_003),
            canonical_url: format!("{base}/article-unsupported"),
            capture_state: "pending".into(),
            html_sha256: None,
            body_text: String::new(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_a:1".into(),
            source_key: None,
            room_id: "room_a".into(),
            sender: "wxid_u1".into(),
            server_id: Some(1),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_700_000_500,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "请查收截图".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "original".into(),
                blob_sha256: Some(img_sha.clone()),
                thumb_sha256: None,
                bytes: Some(img_len),
                mime: Some("image/png".into()),
                filename: None,
                duration_ms: None,
                width: Some(2),
                height: Some(2),
            }],
        }),
    ])?;

    // Ensure the same-source challenge is the last ordinary fetch in this fixture.
    db.conn().execute_batch(
        "UPDATE articles SET updated_ms = CASE canonical_key
             WHEN 'mp:test:4:1' THEN 0 WHEN 'mp:test:1:1' THEN 1
             WHEN 'mp:test:3:1' THEN 2 ELSE 3 END;",
    )?;
    let policy = FetchPolicy {
        allowed_hosts: vec!["127.0.0.1".into(), "localhost".into()],
        allow_private_ips: true,
        min_delay_ms: 0,
        max_delay_ms: 0,
        ..Default::default()
    };

    // The keyword-only response must not pause the host before the valid article is fetched.
    let r1 = fetch::fetch_pending(&mut db, &policy, 10).await?;
    assert_eq!(r1.partial, 1);
    assert_eq!(r1.blocked, 1);
    assert_eq!(r1.deleted, 1);
    assert_eq!(r1.failed, 1);
    assert!(r1.source_paused);
    let (state, html): (String, Option<String>) = db.conn().query_row(
        "SELECT capture_state, html_sha256 FROM articles WHERE canonical_key = 'mp:test:4:1'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(state, "failed");
    assert!(html.is_none());

    // A scheduled refill skips the ordinary queue and does not request the page again.
    let partial_id: i64 = db.conn().query_row(
        "SELECT id FROM articles WHERE canonical_key = 'mp:test:1:1' AND capture_state = 'partial'",
        [],
        |row| row.get(0),
    )?;
    drop(db);
    let root = tmp.path();
    let scheduled = fetch::fetch_pending_with_commit(
        root,
        &policy,
        1,
        fetch::FetchSelection::RefillNext,
        |apply| async move { apply(&mut ArchiveDb::open(root)?) },
    )
    .await?;
    assert_eq!(scheduled.attempted, 1);
    assert_eq!(scheduled.partial, 1);
    let db = ArchiveDb::open(root)?;
    let state: (i64, i64) = db.conn().query_row(
        "SELECT attempts, next_retry_ms FROM article_fetch_state WHERE article_id = ?1",
        [partial_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(state.0, 2);
    assert!(state.1 > wx_db::db::now_ms());
    drop(db);
    img_online.store(true, Ordering::SeqCst);
    let skipped = fetch::fetch_pending_with_commit(
        root,
        &policy,
        1,
        fetch::FetchSelection::RefillNext,
        |_| async { panic!("a future retry must not commit") },
    )
    .await?;
    assert_eq!(skipped.attempted, 0);

    // A targeted refill can still bypass backoff without fetching the page again.
    let r2 = fetch::fetch_pending_with_commit(
        root,
        &policy,
        1,
        fetch::FetchSelection::RefillArticle(partial_id),
        |apply| async move { apply(&mut ArchiveDb::open(root)?) },
    )
    .await?;
    assert_eq!(r2.attempted, 1);
    assert_eq!(r2.completed, 1);
    assert_eq!(page_requests.load(Ordering::SeqCst), 1);
    let mut db = ArchiveDb::open(tmp.path())?;

    // Emoticon fetcher blocks loopback/private IPs by default (SSRF protection).
    let blocked_em = em_fetch::fetch_pending(
        &mut db,
        &EmoticonFetchPolicy {
            allowed_hosts: vec!["127.0.0.1".into()],
            delay_ms: 0,
            ..Default::default()
        },
        10,
    )
    .await?;
    assert_eq!(blocked_em.downloaded, 0);
    assert_eq!(blocked_em.failed, 1);
    assert_eq!(blocked_em.remaining, 0);

    // Clear the backoff recorded by the blocked attempt before retrying with private IPs allowed.
    db.conn().execute("DELETE FROM emoticon_fetch_state", [])?;

    // Fetch pending emoticon original from local mock CDN into `objects/` when allow_private_ips is enabled.
    let em_rep = em_fetch::fetch_pending(
        &mut db,
        &EmoticonFetchPolicy {
            allowed_hosts: vec!["127.0.0.1".into()],
            allow_private_ips: true,
            delay_ms: 0,
            ..Default::default()
        },
        10,
    )
    .await?;
    assert_eq!(em_rep.downloaded, 1);
    assert_eq!(em_rep.remaining, 0);

    // Render offline HTML: must reference `/blob/<sha256>` and contain ZERO external `http://` image URLs!
    let art1_id: i64 = db.conn().query_row(
        "SELECT id FROM articles WHERE canonical_key = 'mp:test:1:1'",
        [],
        |r| r.get(0),
    )?;
    let rendered = render::render_offline(&db, art1_id)?;
    assert_eq!(rendered.capture_state, "complete");
    assert!(rendered.safe_html.contains("/blob/"));
    assert!(!rendered.safe_html.contains("http://127.0.0.1"));

    // Manual MHTML fallback completes the captcha-blocked article.
    let mhtml_html = "<!DOCTYPE html><html><head><title>Unlocked</title></head><body>\
         <div id=\"js_article\"><h1 id=\"activity-name\">手工补全文章</h1>\
         <div id=\"js_content\"><p>通过浏览器保存 MHTML 成功绕过验证码。</p></div></div></body></html>";
    let mhtml_raw = format!(
        "MIME-Version: 1.0\r\nContent-Type: multipart/related; type=\"text/html\"; boundary=\"B1\"\r\n\r\n\
         --B1\r\nContent-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\nContent-Location: {base}/article-captcha\r\n\r\n\
         {mhtml_html}\r\n--B1--\r\n"
    );
    let imp = import::import_bytes(
        &mut db,
        mhtml_raw.as_bytes(),
        true,
        Some("gh_desk"),
        None,
        true,
    )?;
    assert_eq!(imp.capture_state, "complete");
    assert!(imp.article_id > 0);

    // 3. Run decoupled HTTP OCR enrichment (`min_bytes = 1` for tiny 2x2 test PNG).
    let er = enrich::run_enrich(
        &mut db,
        &EnrichOptions {
            kind: "ocr".into(),
            cmd: None,
            endpoint: Some(format!("{base}/mock-ocr")),
            model: "mock-vision-v1".into(),
            since: None,
            room: None,
            limit: 10,
            force: false,
            retry_errors: false,
            retry_stale_empty: false,
            min_bytes: 1,
            concurrency: 4,
            no_index: false,
        },
    )
    .await?;
    assert_eq!(er.enriched, 1);
    assert_eq!(er.messages_reindexed, 1);

    // Verify OCR text is immediately searchable!
    let ocr_hits = search::search_messages(
        &db,
        &search::MessageSearchQuery {
            text: "发票金额".into(),
            kind: Some("ocr".into()),
            limit: 10,
            ..Default::default()
        },
    )?;
    assert_eq!(ocr_hits.total, 1);

    // 4. Spin up `wx-db web` router and verify live read-only + Range + annotation endpoints.
    drop(db); // release write.lock before starting web
    let web_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let web_addr = web_listener.local_addr()?;
    let router = web::build_router(tmp.path().to_path_buf())?;
    tokio::spawn(async move {
        let _ = axum::serve(web_listener, router).await;
    });

    let client = reqwest::Client::new();
    let home = client.get(format!("http://{web_addr}/")).send().await?;
    assert_eq!(home.status(), 200);
    assert!(home.text().await?.contains("<title>wx-db</title>"));

    let st: serde_json::Value = client
        .get(format!("http://{web_addr}/api/status"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(st["messages"], 1);
    assert_eq!(st["articles_total"], 5); // 4 seeded + 1 url:-keyed MHTML

    let blob_resp = client
        .get(format!("http://{web_addr}/blob/{img_sha}"))
        .header("Range", "bytes=0-7")
        .send()
        .await?;
    assert_eq!(blob_resp.status(), 206);
    assert_eq!(blob_resp.bytes().await?.as_ref(), &png[..8]);

    let art_json: serde_json::Value = client
        .get(format!("http://{web_addr}/api/articles/{art1_id}"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(art_json["capture_state"], "complete");
    assert!(art_json["safe_html"].as_str().unwrap().contains("/blob/"));

    // Verify new enriched endpoints: rooms (avatar + announcement), room messages, moments, moments search, transfers.
    let rooms_json: serde_json::Value = client
        .get(format!("http://{web_addr}/api/rooms"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(rooms_json["items"][0]["announcement"], "欢迎新人");
    assert_eq!(rooms_json["items"][0]["avatar_sha256"], img_sha);
    assert!(rooms_json["items"][0]["last_message"]["preview"].is_string());

    let msgs_json: serde_json::Value = client
        .get(format!("http://{web_addr}/api/rooms/room_a/messages"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(msgs_json[0]["sender_name"], "陈一");
    assert_eq!(msgs_json[0]["sender_avatar"], img_sha);

    let moments_json: serde_json::Value = client
        .get(format!("http://{web_addr}/api/moments"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(moments_json.as_array().unwrap().len(), 1);
    assert_eq!(moments_json[0]["author_name"], "陈一");
    assert_eq!(moments_json[0]["like_names"][0], "陈一");
    assert_eq!(moments_json[0]["comments_resolved"][0]["content"], "太稳了");

    let moments_search: serde_json::Value = client
        .get(format!("http://{web_addr}/api/moments/search?q=离线归档"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(moments_search["total"], 1);

    let transfers_json: serde_json::Value = client
        .get(format!("http://{web_addr}/api/transfers"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(transfers_json["items"].as_array().unwrap().len(), 1);

    let notif_json: serde_json::Value = client
        .get(format!("http://{web_addr}/api/moment-notifications"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(notif_json["total"], 1);
    assert_eq!(notif_json["items"].as_array().unwrap().len(), 1);

    // Thumbnail endpoint (allowlisted size succeeds, arbitrary size rejected).
    let thumb_ok = client
        .get(format!("http://{web_addr}/blob/{img_sha}?thumb=240"))
        .send()
        .await?;
    assert_eq!(thumb_ok.status(), 200);
    let thumb_bad = client
        .get(format!("http://{web_addr}/blob/{img_sha}?thumb=123"))
        .send()
        .await?;
    assert_eq!(thumb_bad.status(), 400);

    // Blob refs endpoint covers all 8 reference sites (chat attachment, moment, article assets,
    // contact avatars, and emoticon). When `ffmpeg` with `libwebp` is installed on the test host,
    // `articles::fetch` losslessly re-encodes the 2x2 PNG into a smaller WebP blob with its own SHA.
    let art_asset_sha: String = {
        let ro = ArchiveDb::open_readonly(tmp.path())?;
        ro.conn().query_row(
            "SELECT blob_sha256 FROM article_assets WHERE article_id = ?1 LIMIT 1",
            [art1_id],
            |r| r.get(0),
        )?
    };
    let refs_json: serde_json::Value = client
        .get(format!("http://{web_addr}/api/blobs/{img_sha}/refs"))
        .send()
        .await?
        .json()
        .await?;
    let refs_arr = refs_json.as_array().unwrap();
    if art_asset_sha == img_sha {
        assert_eq!(refs_arr.len(), 6);
        assert!(refs_arr.iter().any(|r| r["role"] == "article_asset"));
    } else {
        assert_eq!(refs_arr.len(), 5);
        let art_refs: serde_json::Value = client
            .get(format!("http://{web_addr}/api/blobs/{art_asset_sha}/refs"))
            .send()
            .await?
            .json()
            .await?;
        let art_refs_arr = art_refs.as_array().unwrap();
        assert!(art_refs_arr.iter().any(|r| r["role"] == "article_asset"));
    }
    assert!(refs_arr.iter().any(|r| r["role"] == "original"));
    assert!(refs_arr.iter().any(|r| r["role"] == "moment"));
    assert!(refs_arr.iter().any(|r| r["role"] == "sticker"));

    for (path, expected_len) in [
        ("/api/rooms/room_a/members", 1usize),
        ("/api/emoticons/packages", 1),
        ("/api/emoticons", 1),
        ("/api/solitaires", 1),
        ("/api/friend-requests", 1),
    ] {
        let arr: serde_json::Value = client
            .get(format!("http://{web_addr}{path}"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(arr.as_array().unwrap().len(), expected_len, "path {path}");
    }
    let prof: serde_json::Value = client
        .get(format!("http://{web_addr}/api/contacts/wxid_u1/profile"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(prof["shared_rooms"].as_array().unwrap().len(), 1);

    // 5. Verify optional Bearer / X-API-Token / Cookie token authentication middleware,
    //    security headers, Secure cookie behind HTTPS proxy, and login rate limiting.
    let auth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let auth_addr = auth_listener.local_addr()?;
    let auth_router =
        web::build_router_with_token(tmp.path().to_path_buf(), Some("secret-tok-123".into()))?;
    tokio::spawn(async move {
        let _ = axum::serve(auth_listener, auth_router).await;
    });

    let ui_resp = client.get(format!("http://{auth_addr}/")).send().await?;
    assert_eq!(ui_resp.status(), 200);
    assert_eq!(ui_resp.headers().get("x-frame-options").unwrap(), "DENY");
    assert_eq!(
        ui_resp.headers().get("referrer-policy").unwrap(),
        "no-referrer"
    );
    assert_eq!(
        ui_resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert!(ui_resp
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()?
        .contains("frame-ancestors 'none'"));

    assert_eq!(
        client
            .get(format!("http://{auth_addr}/api/status"))
            .send()
            .await?
            .status(),
        401
    );
    assert_eq!(
        client
            .get(format!("http://{auth_addr}/blob/{img_sha}"))
            .send()
            .await?
            .status(),
        401
    );
    assert_eq!(
        client
            .get(format!("http://{auth_addr}/api/status"))
            .header("Authorization", "Bearer wrong")
            .send()
            .await?
            .status(),
        401
    );
    assert_eq!(
        client
            .get(format!("http://{auth_addr}/api/status"))
            .header("Authorization", "Bearer secret-tok-123")
            .send()
            .await?
            .status(),
        200
    );
    assert_eq!(
        client
            .get(format!("http://{auth_addr}/api/status"))
            .header("X-API-Token", "secret-tok-123")
            .send()
            .await?
            .status(),
        200
    );
    // Behind an HTTPS reverse proxy, Set-Cookie must carry Secure.
    let https_login = client
        .post(format!("http://{auth_addr}/api/auth/login"))
        .header("X-Forwarded-Proto", "https")
        .json(&serde_json::json!({"token": "secret-tok-123"}))
        .send()
        .await?;
    assert_eq!(https_login.status(), 200);
    assert!(https_login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()?
        .contains("Secure"));

    let login = client
        .post(format!("http://{auth_addr}/api/auth/login"))
        .json(&serde_json::json!({"token": "secret-tok-123"}))
        .send()
        .await?;
    assert_eq!(login.status(), 200);
    let set_cookie = login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()?
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert_eq!(
        client
            .get(format!("http://{auth_addr}/api/status"))
            .header("Cookie", set_cookie)
            .send()
            .await?
            .status(),
        200
    );

    // Repeated invalid login attempts trigger 429 Too Many Requests.
    for _ in 0..10 {
        let r = client
            .post(format!("http://{auth_addr}/api/auth/login"))
            .json(&serde_json::json!({"token": "bad"}))
            .send()
            .await?;
        assert_eq!(r.status(), 401);
    }
    let blocked = client
        .post(format!("http://{auth_addr}/api/auth/login"))
        .json(&serde_json::json!({"token": "secret-tok-123"}))
        .send()
        .await?;
    assert_eq!(blocked.status(), 429);

    Ok(())
}

#[tokio::test]
async fn web_redesign_api_endpoints_and_annotations() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "wxid_me")?;

    db.ingest_batch(&[
        IngestRecord::Contact(ContactInput {
            handle: "wxid_alice".into(),
            kind: "person".into(),
            nickname: Some("Alice".into()),
            remark: Some("林知夏".into()),
            ..Default::default()
        }),
        IngestRecord::Contact(ContactInput {
            handle: "wxid_bob".into(),
            kind: "person".into(),
            nickname: Some("陈一舟".into()),
            ..Default::default()
        }),
        IngestRecord::Contact(ContactInput {
            handle: "room_hike".into(),
            kind: "group".into(),
            nickname: Some("周末徒步小分队".into()),
            ..Default::default()
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_hike:101".into(),
            source_key: None,
            room_id: "room_hike".into(),
            sender: "wxid_alice".into(),
            server_id: Some(101),
            msg_type: 49,
            sub_type: 2000,
            sent_ts: 1_700_001_000,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "[发起转账 ￥86.00] 门票与大巴 AA".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: serde_json::json!({
                "content": "<msg><appmsg><type>2000</type><wcpayinfo><feedesc>￥86.00</feedesc><pay_memo>门票与大巴 AA</pay_memo><paysubtype>1</paysubtype><transferid>tr_101</transferid></wcpayinfo></appmsg></msg>"
            })
            .to_string(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_hike:102".into(),
            source_key: None,
            room_id: "room_hike".into(),
            sender: "wxid_bob".into(),
            server_id: Some(102),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_001_100,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "韬光段台阶多，记得带登山杖".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_hike:103".into(),
            source_key: None,
            room_id: "room_hike".into(),
            sender: "wxid_me".into(),
            server_id: Some(103),
            msg_type: 49,
            sub_type: 2001,
            sent_ts: 1_700_001_200,
            sort_seq: 3,
            outgoing: true,
            recalled: false,
            text: "[微信红包] 登顶奖励，人人有份".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: serde_json::json!({
                "content": "<msg><appmsg><type>2001</type><wcpayinfo><sendertitle>登顶奖励，人人有份</sendertitle></wcpayinfo></appmsg></msg>"
            })
            .to_string(),
            attachments: vec![],
        }),
        IngestRecord::Transfer(TransferInput {
            transfer_id: "tr_101".into(),
            kind: "transfer".into(),
            room_id: Some("room_hike".into()),
            payer: Some("wxid_alice".into()),
            receiver: Some("wxid_me".into()),
            server_id: Some(101),
            status_code: Some(3),
            begin_ts: Some(1_700_001_000),
            modified_ts: None,
            raw_json: None,
        }),
        IngestRecord::Transfer(TransferInput {
            transfer_id: "rp_103".into(),
            kind: "red_envelope".into(),
            room_id: Some("room_hike".into()),
            payer: Some("wxid_me".into()),
            receiver: None,
            server_id: Some(103),
            status_code: Some(3),
            begin_ts: Some(1_700_001_200),
            modified_ts: None,
            raw_json: None,
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:test:refs:1".into(),
            publisher_id: "gh_trail".into(),
            publisher_name: Some("山野笔记".into()),
            title: Some("杭州西湖群山十条经典徒步线路".into()),
            author: Some("阿树".into()),
            published_ts: Some(1_700_000_500),
            canonical_url: "https://mp.weixin.qq.com/s/test-trail".into(),
            capture_state: "complete".into(),
            html_sha256: None,
            body_text: "灵隐进山，北高峰，韬光寺。".into(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: Some("srv:room_hike:102".into()),
            ref_item_index: 0,
        }),
    ])?;

    let msg_bob_id: i64 = db.conn().query_row(
        "SELECT id FROM messages WHERE msg_key = 'srv:room_hike:102'",
        [],
        |r| r.get(0),
    )?;
    let art_id: i64 = db.conn().query_row(
        "SELECT id FROM articles WHERE canonical_key = 'mp:test:refs:1'",
        [],
        |r| r.get(0),
    )?;
    // Import a CSV statement via CLI/DB API (Web CSV upload is disabled by design).
    #[cfg(feature = "ledger")]
    {
        let sample_csv = "\u{feff}微信支付账单明细,,,,,,,,\n\
交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\n\
2026-11-30 19:42:00,商户消费,生鲜超市,周末食材,支出,¥128.60,零钱,支付成功,4200001001,M1001,/\n\
2026-11-29 12:10:00,转账,林知夏,十月聚餐 AA,收入,¥120.00,零钱,已收钱,4200001002,M1002,/\n";
        db.import_csv_bytes(
            sample_csv.as_bytes(),
            Some("202611.csv".into()),
            "wechat_pay_csv",
            None,
        )?;
    }
    search::rebuild(&db)?;
    drop(db);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = web::build_router(tmp.path().to_path_buf())?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = reqwest::Client::new();

    // 1. UI CSP strictly forbids external CDNs and inline scripts.
    let home = client.get(format!("http://{addr}/")).send().await?;
    assert_eq!(home.status(), 200);
    let csp = home
        .headers()
        .get("content-security-policy")
        .unwrap()
        .to_str()?;
    assert!(!csp.contains("fonts.googleapis.com"));
    assert!(!csp.contains("fonts.gstatic.com"));
    assert!(csp.contains("script-src 'self'"));
    assert!(csp.contains("font-src 'self'"));
    let body = home.text().await?;
    assert!(body.contains("<title>wx-db</title>"));

    // SPA History API fallback serves index.html on client routes.
    let spa_search = client.get(format!("http://{addr}/search")).send().await?;
    assert_eq!(spa_search.status(), 200);
    assert!(spa_search.text().await?.contains("<title>wx-db</title>"));

    // 2. /api/transfers returns enriched items + summary (no fabricated red-packet counts).
    let transfers: serde_json::Value = client
        .get(format!("http://{addr}/api/transfers"))
        .send()
        .await?
        .json()
        .await?;
    let arr = transfers["items"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(transfers["summary"]["in_count"], 1);
    assert_eq!(transfers["summary"]["in_sum_cents"], 8600);
    let tr = arr.iter().find(|x| x["transfer_id"] == "tr_101").unwrap();
    assert_eq!(tr["amount"], "¥86.00");
    assert_eq!(tr["amount_cents"], 8600);
    assert_eq!(tr["memo"], "门票与大巴 AA");
    assert_eq!(tr["direction"], "in");
    assert_eq!(tr["room_title"], "周末徒步小分队");
    assert_eq!(tr["payer_name"], "林知夏");
    assert_eq!(tr["status_text"], "已收款");
    assert!(tr["message_id"].as_i64().is_some());

    let rp = arr.iter().find(|x| x["transfer_id"] == "rp_103").unwrap();
    assert_eq!(rp["kind"], "red_envelope");
    assert_eq!(rp["memo"], "登顶奖励，人人有份");
    assert_eq!(rp["direction"], "out");
    assert_eq!(rp["is_mine"], true);
    assert_eq!(rp["status_text"], "已领完");

    // 3. Sender filtering, disjunctive structured facets, and /api/search/counts.
    let room_bob: serde_json::Value = client
        .get(format!(
            "http://{addr}/api/rooms/room_hike/messages?sender=wxid_bob"
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(room_bob.as_array().unwrap().len(), 1);
    assert_eq!(room_bob[0]["id"], msg_bob_id);

    let around_bob: serde_json::Value = client
        .get(format!(
            "http://{addr}/api/rooms/room_hike/messages?around={msg_bob_id}&limit=10"
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(around_bob.as_array().unwrap().len(), 3);

    let single_msg: serde_json::Value = client
        .get(format!("http://{addr}/api/messages/{msg_bob_id}"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(single_msg["id"], msg_bob_id);
    assert_eq!(single_msg["sender_name"], "陈一舟");

    let search_bob: serde_json::Value = client
        .get(format!(
            "http://{addr}/api/search?room=room_hike&sender=wxid_bob"
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(search_bob["total"], 1);
    assert_eq!(search_bob["hits"][0]["id"], msg_bob_id);
    assert_eq!(search_bob["hits"][0]["room_title"], "周末徒步小分队");
    assert!(search_bob["facets"]["room"].is_object());
    assert!(search_bob["facets"]["sender"].is_object());
    assert!(search_bob["facets"]["kind"].is_object());
    assert!(search_bob["facets"]["month"].is_object());
    // Disjunctive sender facet still includes other senders in the room!
    assert_eq!(search_bob["facets"]["sender"]["wxid_alice"], 1);

    let counts: serde_json::Value = client
        .get(format!("http://{addr}/api/search/counts?q=登山杖"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(counts["messages"], 1);

    // Directory search by pinyin initials.
    let dir: serde_json::Value = client
        .get(format!("http://{addr}/api/directory?q=lzx"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(dir["people"][0]["handle"], "wxid_alice");

    // Rooms search by pinyin / title.
    let rooms_q: serde_json::Value = client
        .get(format!("http://{addr}/api/rooms?q=徒步"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(rooms_q["items"].as_array().unwrap().len(), 1);
    assert_eq!(rooms_q["items"][0]["room_id"], "room_hike");

    // Pin and unpin room via POST /api/rooms/{room_id}/pin.
    let pin_resp: serde_json::Value = client
        .post(format!("http://{addr}/api/rooms/room_hike/pin"))
        .json(&serde_json::json!({ "pinned": true }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pin_resp["ok"], true);
    assert!(pin_resp["pinned_ts"].as_i64().is_some_and(|t| t > 0));
    let pinned_list: serde_json::Value = client
        .get(format!("http://{addr}/api/rooms?pinned=1"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pinned_list["total"], 1);
    let unpin_resp: serde_json::Value = client
        .post(format!("http://{addr}/api/rooms/room_hike/pin"))
        .json(&serde_json::json!({ "pinned": false }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(unpin_resp["ok"], true);
    assert!(unpin_resp["pinned_ts"].is_null());
    let pinned_after: serde_json::Value = client
        .get(format!("http://{addr}/api/rooms?pinned=1"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pinned_after["total"], 0);

    // Room media endpoint.
    let media_empty: serde_json::Value = client
        .get(format!("http://{addr}/api/rooms/room_hike/media?kind=link"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(media_empty["total"], 1);
    assert_eq!(media_empty["items"][0]["article_id"], art_id);

    // 4. Article detail includes canonical_url, missing_images, refs, and refetch queue.
    let art: serde_json::Value = client
        .get(format!("http://{addr}/api/articles/{art_id}"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(art["canonical_url"], "https://mp.weixin.qq.com/s/test-trail");
    assert_eq!(art["missing_images"], 0);
    assert_eq!(art["refs"].as_array().unwrap().len(), 1);
    assert_eq!(art["refs"][0]["message_id"], msg_bob_id);
    assert_eq!(art["refs"][0]["room_title"], "周末徒步小分队");

    let refetch: serde_json::Value = client
        .post(format!("http://{addr}/api/articles/{art_id}/refetch"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(refetch["queued"], true);
    let art_after: serde_json::Value = client
        .get(format!("http://{addr}/api/articles/search?state=pending"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(art_after["total"], 1);
    assert_eq!(art_after["state_counts"]["pending"], 1);

    let cursor = format!("{}:{}", i64::MAX, i64::MAX);
    let art_page: serde_json::Value = client
        .get(format!("http://{addr}/api/articles/search"))
        .query(&[("state", "pending"), ("count", "false"), ("cursor", &cursor)])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(art_page["hits"], art_after["hits"]);
    assert_eq!(art_page["next_cursor"], art_after["next_cursor"]);
    assert_eq!(art_page["total"], 0);
    assert_eq!(art_page["state_counts"], serde_json::json!({}));

    // 5. /api/annotate + /api/tags + /api/saved-searches CRUD.
    assert_eq!(
        client
            .post(format!("http://{addr}/api/annotate"))
            .json(&serde_json::json!({"kind":"message","id":msg_bob_id,"note":"AA 已结清"}))
            .send()
            .await?
            .status(),
        200
    );
    assert_eq!(
        client
            .post(format!("http://{addr}/api/annotate"))
            .json(&serde_json::json!({"kind":"message","id":msg_bob_id,"tags":["徒步","2026"]}))
            .send()
            .await?
            .status(),
        200
    );
    let tags: serde_json::Value = client
        .get(format!("http://{addr}/api/tags"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(tags.as_array().unwrap().len(), 2);

    let created_ss: serde_json::Value = client
        .post(format!("http://{addr}/api/saved-searches"))
        .json(&serde_json::json!({
            "name": "徒步装备",
            "q": "登山杖",
            "filters": { "room": "room_hike" }
        }))
        .send()
        .await?
        .json()
        .await?;
    let ss_id = created_ss["id"].as_i64().unwrap();
    let list_ss: serde_json::Value = client
        .get(format!("http://{addr}/api/saved-searches"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(list_ss.as_array().unwrap().len(), 1);
    assert_eq!(list_ss[0]["name"], "徒步装备");
    assert_eq!(
        client
            .patch(format!("http://{addr}/api/saved-searches/{ss_id}"))
            .json(&serde_json::json!({"last_seen_ts": 1_700_000_000}))
            .send()
            .await?
            .status(),
        200
    );
    let list_ss2: serde_json::Value = client
        .get(format!("http://{addr}/api/saved-searches"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(list_ss2[0]["new_count"], 1);
    assert_eq!(
        client
            .delete(format!("http://{addr}/api/saved-searches/{ss_id}"))
            .send()
            .await?
            .status(),
        200
    );

    let ctx1: serde_json::Value = client
        .get(format!("http://{addr}/api/messages/{msg_bob_id}/context"))
        .send()
        .await?
        .json()
        .await?;
    let m1 = ctx1
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == msg_bob_id)
        .unwrap();
    assert_eq!(m1["note"], "AA 已结清");
    assert!(m1["tags_json"].as_str().unwrap().contains("徒步"));

    assert_eq!(
        client
            .post(format!("http://{addr}/api/annotate"))
            .json(&serde_json::json!({"kind":"message","id":msg_bob_id,"note":null}))
            .send()
            .await?
            .status(),
        200
    );
    let ctx2: serde_json::Value = client
        .get(format!("http://{addr}/api/messages/{msg_bob_id}/context"))
        .send()
        .await?
        .json()
        .await?;
    let m2 = ctx2
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == msg_bob_id)
        .unwrap();
    assert!(m2["note"].is_null());

    // 6. Read-only Ledger endpoints (Web CSV upload must be disabled).
    #[cfg(feature = "ledger")]
    {
        let upload_disabled = client
            .post(format!("http://{addr}/api/ledger/import-csv"))
            .body("test")
            .send()
            .await?;
        assert!(matches!(upload_disabled.status().as_u16(), 404 | 405));

        let summary: serde_json::Value = client
            .get(format!("http://{addr}/api/ledger/summary?month=2026-11&currency=CNY"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(summary["enabled"], true);
        assert_eq!(summary["expense_minor"], 12860);
        assert_eq!(summary["income_minor"], 12000);
        assert_eq!(summary["counts"]["entries"], 2);
        assert_eq!(summary["counts"]["transfers"], 1);
        assert_eq!(summary["counts"]["red_packets"], 1);

        let entries: serde_json::Value = client
            .get(format!("http://{addr}/api/ledger/entries?month=2026-11&currency=CNY"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(entries["total"], 2);

        let stmts: serde_json::Value = client
            .get(format!("http://{addr}/api/ledger/statements"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(stmts.as_array().unwrap().len(), 1);

        let issues: serde_json::Value = client
            .get(format!("http://{addr}/api/ledger/issues"))
            .send()
            .await?
            .json()
            .await?;
        assert!(issues["issues"].is_array());

        let bc = client
            .get(format!("http://{addr}/api/ledger/export?format=beancount"))
            .send()
            .await?;
        assert_eq!(bc.status(), 200);
        let bc_text = bc.text().await?;
        assert!(bc_text.contains("128.60 CNY"));

        let csv_exp = client
            .get(format!("http://{addr}/api/ledger/export?format=csv"))
            .send()
            .await?;
        assert_eq!(csv_exp.status(), 200);
        assert!(csv_exp.text().await?.contains("生鲜超市"));
    }

    Ok(())
}

#[tokio::test]
async fn web_performance_caching_compression_thumbnails_and_fast_search() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "wxid_perf")?;

    // Create 3 test image blobs: large opaque PNG, small compact JPEG, and GIF.
    let large_png = {
        let mut img = image::RgbImage::new(600, 400);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
        }
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img).write_to(&mut buf, image::ImageFormat::Png)?;
        buf.into_inner()
    };
    let (large_sha, _) = objects::put_bytes(db.paths(), &large_png)?;

    let small_jpg = {
        let mut img = image::RgbImage::new(80, 80);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([(x * 3) as u8, (y * 3) as u8, 128]);
        }
        let mut buf = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 75);
        enc.encode(img.as_raw(), 80, 80, image::ExtendedColorType::Rgb8)?;
        buf
    };
    let (small_sha, _) = objects::put_bytes(db.paths(), &small_jpg)?;

    let gif_bytes = {
        let img = image::RgbaImage::from_pixel(320, 320, image::Rgba([20, 140, 220, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img).write_to(&mut buf, image::ImageFormat::Gif)?;
        buf.into_inner()
    };
    let (gif_sha, _) = objects::put_bytes(db.paths(), &gif_bytes)?;

    let mut records: Vec<IngestRecord> = Vec::new();
    for i in 0..5 {
        let room_id = format!("room_perf_{i}@chatroom");
        records.push(IngestRecord::Contact(ContactInput {
            handle: room_id.clone(),
            kind: if i % 2 == 0 { "group" } else { "person" }.into(),
            nickname: Some(format!("测试会话 {i}")),
            announcement: Some("公告内容重复填充用于测试 HTTP 压缩效果 ".repeat(20)),
            ..Default::default()
        }));
        records.push(IngestRecord::Message(MessageInput {
            msg_key: format!("perf-m-{i}"),
            source_key: None,
            room_id,
            sender: "wxid_perf".into(),
            server_id: Some(1000 + i),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_100 + i * 10,
            sort_seq: 0,
            outgoing: true,
            recalled: false,
            text: format!("今天讨论性能调优与缓存策略 #{i}"),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }));
    }
    for idx in 0..3 {
        records.push(IngestRecord::Emoticon(wx_db::db::EmoticonInput {
            md5: format!("em_md5_{idx}"),
            package_id: Some("pkg_1".into()),
            caption: Some(format!("表情 {idx}")),
            emoticon_type: Some(1),
            blob_sha256: Some(gif_sha.clone()),
            cdn_url: None,
            thumb_url: None,
            encrypt_url: None,
            aes_key: None,
        }));
    }
    db.ingest_batch(&records)?;
    search::rebuild(&db)?;
    drop(db);

    let router = web::build_router(dir.path().to_path_buf())?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    // reqwest client without auto-decompression so we can assert wire Content-Encoding headers.
    let client = reqwest::Client::builder().no_gzip().build()?;

    // 1. Immutable caching + ETag + 304 Not Modified on /blob/{sha}.
    let blob_resp = client
        .get(format!("http://{addr}/blob/{large_sha}?thumb=240"))
        .header("Accept-Encoding", "zstd, gzip")
        .send()
        .await?;
    assert_eq!(blob_resp.status(), 200);
    assert_eq!(
        blob_resp.headers().get("cache-control").and_then(|v| v.to_str().ok()),
        Some("private, max-age=31536000, immutable")
    );
    assert!(
        blob_resp.headers().get("content-encoding").is_none(),
        "binary /blob/* responses must not be double-compressed"
    );
    assert_eq!(
        blob_resp.headers().get("content-type").and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );
    let etag = blob_resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("blob must include ETag")
        .to_string();
    let thumb_bytes = blob_resp.bytes().await?;
    assert!(
        thumb_bytes.len() < large_png.len(),
        "lossy JPEG thumbnail ({}) must be smaller than original PNG ({})",
        thumb_bytes.len(),
        large_png.len()
    );

    let not_mod = client
        .get(format!("http://{addr}/blob/{large_sha}?thumb=240"))
        .header("If-None-Match", &etag)
        .send()
        .await?;
    assert_eq!(not_mod.status(), 304);

    // 2. Small JPEG must NOT be bloated by ?thumb=240.
    let small_resp = client
        .get(format!("http://{addr}/blob/{small_sha}?thumb=240"))
        .send()
        .await?;
    assert_eq!(small_resp.status(), 200);
    let small_thumb_bytes = small_resp.bytes().await?;
    assert!(
        small_thumb_bytes.len() <= small_jpg.len(),
        "already-small JPEG ({}) must not inflate ({})",
        small_jpg.len(),
        small_thumb_bytes.len()
    );

    // 3. GIF thumbnail succeeds and produces a compact resized image.
    let gif_thumb = client
        .get(format!("http://{addr}/blob/{gif_sha}?thumb=240"))
        .send()
        .await?;
    assert_eq!(gif_thumb.status(), 200);
    let gif_thumb_bytes = gif_thumb.bytes().await?;
    assert!(!gif_thumb_bytes.is_empty());

    // 4. HTTP compression on JSON APIs (zstd & gzip).
    let zstd_resp = client
        .get(format!("http://{addr}/api/rooms?limit=10"))
        .header("Accept-Encoding", "zstd, gzip")
        .send()
        .await?;
    assert_eq!(zstd_resp.status(), 200);
    assert_eq!(
        zstd_resp.headers().get("content-encoding").and_then(|v| v.to_str().ok()),
        Some("zstd")
    );
    let zstd_raw = zstd_resp.bytes().await?;
    let decompressed = zstd::bulk::decompress(&zstd_raw, 1024 * 1024)?;
    let rooms_json: serde_json::Value = serde_json::from_slice(&decompressed)?;
    assert_eq!(rooms_json["total"], 5);
    assert_eq!(rooms_json["items"].as_array().unwrap().len(), 5);

    let gzip_resp = client
        .get(format!("http://{addr}/api/rooms?kind=group&limit=2&cursor=1"))
        .header("Accept-Encoding", "gzip")
        .send()
        .await?;
    assert_eq!(gzip_resp.status(), 200);
    assert_eq!(
        gzip_resp.headers().get("content-encoding").and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let gz_raw = gzip_resp.bytes().await?;
    let mut gz_dec = flate2::read::GzDecoder::new(gz_raw.as_ref());
    let mut gz_str = String::new();
    std::io::Read::read_to_string(&mut gz_dec, &mut gz_str)?;
    let paged_rooms: serde_json::Value = serde_json::from_str(&gz_str)?;
    assert_eq!(paged_rooms["total"], 3);
    assert_eq!(paged_rooms["items"].as_array().unwrap().len(), 2);

    // 5. Search with facets=false skips facets & facet_titles while keeping exact hits/total.
    let fast_search: serde_json::Value = client
        .get(format!("http://{addr}/api/search?q=今天&limit=2&facets=false"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(fast_search["total"], 5);
    assert_eq!(fast_search["hits"].as_array().unwrap().len(), 2);
    assert!(fast_search["facets"]["room"].as_object().unwrap().is_empty());
    assert!(fast_search["facets"]["kind"].as_object().unwrap().is_empty());
    assert!(fast_search["facet_titles"].as_object().unwrap().is_empty());

    // 6. Emoticon pagination (offset + limit).
    let em_page: serde_json::Value = client
        .get(format!("http://{addr}/api/emoticons?offset=1&limit=2"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(em_page.as_array().unwrap().len(), 2);

    // 7. Aggregated /api/search/overview returns counts + previews in one round-trip.
    let overview: serde_json::Value = client
        .get(format!("http://{addr}/api/search/overview?q=今天"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(overview["counts"]["messages"], 5);
    assert_eq!(overview["messages"]["total"], 5);
    assert_eq!(overview["messages"]["hits"].as_array().unwrap().len(), 5);
    assert!(overview["directory"]["people"].is_array());
    assert!(overview["ledger"]["transfers"].is_array());

    // 8. Pre-compressed embedded index serves cleanly with and without Accept-Encoding: zstd.
    let idx_plain = client.get(format!("http://{addr}/")).send().await?;
    assert_eq!(idx_plain.status(), 200);
    let idx_html = idx_plain.text().await?;
    assert!(idx_html.contains("<!doctype html>") || idx_html.contains("<!DOCTYPE html>"));

    let idx_zstd = client
        .get(format!("http://{addr}/"))
        .header("Accept-Encoding", "zstd")
        .send()
        .await?;
    assert_eq!(idx_zstd.status(), 200);
    if idx_zstd.headers().get("content-encoding").and_then(|v| v.to_str().ok()) == Some("zstd") {
        let dec = zstd::stream::decode_all(idx_zstd.bytes().await?.as_ref())?;
        let s = String::from_utf8(dec)?;
        assert!(s.contains("<!doctype html>") || s.contains("<!DOCTYPE html>"));
    }

    Ok(())
}

#[tokio::test]
async fn ios_rich_data_web_api_support() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "wxid_me")?;
    let (img_sha, img_len) = objects::put_bytes(db.paths(), &minimal_png())?;
    let (live_sha, live_len) = objects::put_bytes(db.paths(), b"fake-live-photo-mp4")?;

    db.ingest_batch(&[
        IngestRecord::Contact(ContactInput {
            handle: "gh_techweekly".into(),
            kind: "official".into(),
            nickname: Some("科技周刊".into()),
            ..Default::default()
        }),
        IngestRecord::Contact(ContactInput {
            handle: "room_ios".into(),
            kind: "person".into(),
            nickname: Some("小林".into()),
            ..Default::default()
        }),
        // 1. Live Photo message: main image + main_live_video (role = live_video)
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_ios:1".into(),
            source_key: None,
            room_id: "room_ios".into(),
            sender: "wxid_me".into(),
            server_id: Some(1),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_700_010_050,
            sort_seq: 1,
            outgoing: true,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![
                AttachmentInput {
                    slot: "main".into(),
                    role: "image".into(),
                    blob_sha256: Some(img_sha),
                    thumb_sha256: None,
                    quality: "original".into(),
                    filename: None,
                    duration_ms: None,
                    width: Some(1200),
                    height: Some(900),
                    bytes: Some(img_len),
                    mime: Some("image/png".into()),
                },
                AttachmentInput {
                    slot: "main_live_video".into(),
                    role: "live_video".into(),
                    blob_sha256: Some(live_sha),
                    thumb_sha256: None,
                    quality: "original".into(),
                    filename: None,
                    duration_ms: Some(2500),
                    width: None,
                    height: None,
                    bytes: Some(live_len),
                    mime: Some("video/mp4".into()),
                },
            ],
        }),
        // 2. Multi-article brand timeline push in gh_* room
        IngestRecord::Message(MessageInput {
            msg_key: "srv:gh_techweekly:10".into(),
            source_key: None,
            room_id: "gh_techweekly".into(),
            sender: "gh_techweekly".into(),
            server_id: Some(10),
            msg_type: 49,
            sub_type: 5,
            sent_ts: 1_700_010_000,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "本周头条与次条".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: r#"{"source":"ios_brand_timeline"}"#.into(),
            attachments: vec![],
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:gh:1".into(),
            publisher_id: "gh_techweekly".into(),
            publisher_name: Some("科技周刊".into()),
            title: Some("头条：本地优先架构实践".into()),
            author: None,
            published_ts: Some(1_700_010_000),
            canonical_url: "https://mp.weixin.qq.com/s/gh-1".into(),
            capture_state: "complete".into(),
            html_sha256: None,
            body_text: "本地优先架构详解".into(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: Some("srv:gh_techweekly:10".into()),
            ref_item_index: 0,
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:gh:2".into(),
            publisher_id: "gh_techweekly".into(),
            publisher_name: Some("科技周刊".into()),
            title: Some("次条：SQLite 索引调优".into()),
            author: None,
            published_ts: Some(1_700_010_000),
            canonical_url: "https://mp.weixin.qq.com/s/gh-2".into(),
            capture_state: "pending".into(),
            html_sha256: None,
            body_text: String::new(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: Some("srv:gh_techweekly:10".into()),
            ref_item_index: 1,
        }),
        // 3. iOS red envelope with status_code = NULL
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_ios:2".into(),
            source_key: None,
            room_id: "room_ios".into(),
            sender: "room_ios".into(),
            server_id: Some(2),
            msg_type: 49,
            sub_type: 2001,
            sent_ts: 1_700_010_100,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "[微信红包] 新年快乐".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        IngestRecord::Transfer(TransferInput {
            transfer_id: "hb:ios_999".into(),
            kind: "red_envelope".into(),
            room_id: Some("room_ios".into()),
            payer: Some("room_ios".into()),
            receiver: Some("wxid_me".into()),
            server_id: Some(2),
            status_code: None,
            begin_ts: Some(1_700_010_100),
            modified_ts: None,
            raw_json: Some(r#"{"ios_status":1}"#.into()),
        }),
        // 4. Historical stranger friend request with remark (fromnickname) & scene
        IngestRecord::FriendRequest(wx_db::db::FriendRequestInput {
            username: "v3_abc123@stranger".into(),
            req_type: Some(1),
            ts: 1_700_010_200,
            content: Some("你好，我是摄影群里的阿杰".into()),
            is_sender: false,
            scene: Some(14),
            remark: Some("阿杰".into()),
            labels_json: None,
        }),
    ])?;

    let a1: i64 = db
        .conn()
        .query_row("SELECT id FROM articles WHERE canonical_key = 'mp:gh:1'", [], |r| r.get(0))?;
    let a2: i64 = db
        .conn()
        .query_row("SELECT id FROM articles WHERE canonical_key = 'mp:gh:2'", [], |r| r.get(0))?;
    drop(db);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = web::build_router(tmp.path().to_path_buf())?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = reqwest::Client::new();

    // 1. Live Photo attachments preserved; live_video excluded from room video tab
    let ios_msgs: serde_json::Value = client
        .get(format!("http://{addr}/api/rooms/room_ios/messages"))
        .send()
        .await?
        .json()
        .await?;
    let lp = ios_msgs
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["msg_type"] == 3)
        .unwrap();
    assert_eq!(lp["attachments"][0]["slot"], "main");
    assert_eq!(lp["attachments"][1]["slot"], "main_live_video");
    assert_eq!(lp["attachments"][1]["role"], "live_video");

    let video_tab: serde_json::Value = client
        .get(format!("http://{addr}/api/rooms/room_ios/media?kind=video"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(video_tab["total"], 0);

    // 2. Multi-article gh_* push returns ordered `articles[]`
    let gh_msgs: serde_json::Value = client
        .get(format!("http://{addr}/api/rooms/gh_techweekly/messages"))
        .send()
        .await?
        .json()
        .await?;
    let arts = gh_msgs[0]["articles"].as_array().unwrap();
    assert_eq!(arts.len(), 2);
    assert_eq!(arts[0]["article_id"], a1);
    assert_eq!(arts[1]["article_id"], a2);

    // 3. iOS red envelope with NULL status_code defaults cleanly to "红包"
    let rp_msg = ios_msgs
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["sub_type"] == 2001)
        .unwrap();
    assert_eq!(rp_msg["transfer_status"], "红包");
    let tr_res: serde_json::Value = client
        .get(format!("http://{addr}/api/transfers?kind=red_envelope"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(tr_res["items"][0]["status_text"], "红包");

    // 4. Friend requests prioritize remark over @stranger username and support filtering
    let frs: serde_json::Value = client
        .get(format!("http://{addr}/api/friend-requests?limit=200&direction=in&q=阿杰"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(frs.as_array().unwrap().len(), 1);
    assert_eq!(frs[0]["display_name"], "阿杰");
    assert_eq!(frs[0]["scene"], 14);

    Ok(())
}

#[tokio::test]
async fn group_transfers_exclude_third_party_from_ledger_and_enrich_chat_cards() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    // Mirror real production archives where meta.account is a logical label ("personal")
    // while outgoing messages carry the owner's actual WeChat handle ("wxid_owner").
    let mut db = ArchiveDb::init(tmp.path(), "personal")?;

    db.ingest_batch(&[
        IngestRecord::Contact(ContactInput {
            handle: "wxid_owner".into(),
            kind: "person".into(),
            nickname: Some("Owner".into()),
            ..Default::default()
        }),
        IngestRecord::Contact(ContactInput {
            handle: "wxid_alice".into(),
            kind: "person".into(),
            nickname: Some("Alice".into()),
            remark: Some("阿丽".into()),
            ..Default::default()
        }),
        IngestRecord::Contact(ContactInput {
            handle: "wxid_bob".into(),
            kind: "person".into(),
            nickname: Some("Bob".into()),
            ..Default::default()
        }),
        IngestRecord::Contact(ContactInput {
            handle: "group_team@chatroom".into(),
            kind: "group".into(),
            nickname: Some("测试群".into()),
            ..Default::default()
        }),
        // 1. Third-party group transfer: Alice -> Bob (neither is owner), initiate + receipt bubbles.
        IngestRecord::Message(MessageInput {
            msg_key: "srv:group_team@chatroom:201".into(),
            source_key: None,
            room_id: "group_team@chatroom".into(),
            sender: "wxid_alice".into(),
            server_id: Some(201),
            msg_type: 49,
            sub_type: 2000,
            sent_ts: 1_700_020_100,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "[发起转账 ￥35.00]".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: serde_json::json!({
                "content": "<msg><appmsg><type>2000</type><wcpayinfo><paysubtype>1</paysubtype><feedesc><![CDATA[￥35.00]]></feedesc><transferid><![CDATA[tr_third_party]]></transferid><payer_username><![CDATA[wxid_alice]]></payer_username><receiver_username><![CDATA[wxid_bob]]></receiver_username></wcpayinfo></appmsg></msg>"
            })
            .to_string(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:group_team@chatroom:202".into(),
            source_key: None,
            room_id: "group_team@chatroom".into(),
            sender: "wxid_bob".into(),
            server_id: Some(202),
            msg_type: 49,
            sub_type: 2000,
            sent_ts: 1_700_020_120,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "[已收款 ￥35.00]".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: serde_json::json!({
                "content": "<msg><appmsg><type>2000</type><wcpayinfo><paysubtype>3</paysubtype><feedesc><![CDATA[￥35.00]]></feedesc><transferid><![CDATA[tr_third_party]]></transferid><payer_username><![CDATA[wxid_alice]]></payer_username><receiver_username><![CDATA[wxid_bob]]></receiver_username></wcpayinfo></appmsg></msg>"
            })
            .to_string(),
            attachments: vec![],
        }),
        IngestRecord::Transfer(TransferInput {
            transfer_id: "tr_third_party".into(),
            kind: "transfer".into(),
            room_id: Some("group_team@chatroom".into()),
            payer: Some("wxid_alice".into()),
            receiver: Some("wxid_bob".into()),
            server_id: Some(201),
            status_code: Some(3),
            begin_ts: Some(1_700_020_100),
            modified_ts: Some(1_700_020_120),
            raw_json: None,
        }),
        // 2. iOS-style group transfer sent by owner: NULL payer/receiver in DB and misleading status_code=3,
        //    while XML holds payer_username, receiver_username, and paysubtype=9 (refunded).
        IngestRecord::Message(MessageInput {
            msg_key: "srv:group_team@chatroom:203".into(),
            source_key: None,
            room_id: "group_team@chatroom".into(),
            sender: "wxid_owner".into(),
            server_id: Some(203),
            msg_type: 49,
            sub_type: 2000,
            sent_ts: 1_700_020_200,
            sort_seq: 3,
            outgoing: true,
            recalled: false,
            text: "[转账 ¥10.00] 拼单".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: serde_json::json!({
                "content": "<msg><appmsg><type>2000</type><wcpayinfo><paysubtype>9</paysubtype><feedesc><![CDATA[¥10.00]]></feedesc><pay_memo><![CDATA[拼单]]></pay_memo><transferid><![CDATA[tr_ios_refund]]></transferid><payer_username><![CDATA[wxid_owner]]></payer_username><receiver_username><![CDATA[wxid_bob]]></receiver_username></wcpayinfo></appmsg></msg>"
            })
            .to_string(),
            attachments: vec![],
        }),
        IngestRecord::Transfer(TransferInput {
            transfer_id: "tr_ios_refund".into(),
            kind: "transfer".into(),
            room_id: Some("group_team@chatroom".into()),
            payer: None,
            receiver: None,
            server_id: Some(203),
            status_code: Some(3),
            begin_ts: Some(1_700_020_200),
            modified_ts: None,
            raw_json: Some(r#"{"source":"ios_backup","ios_status":1}"#.into()),
        }),
        // 3. Group transfer received by owner from Alice.
        IngestRecord::Message(MessageInput {
            msg_key: "srv:group_team@chatroom:204".into(),
            source_key: None,
            room_id: "group_team@chatroom".into(),
            sender: "wxid_alice".into(),
            server_id: Some(204),
            msg_type: 49,
            sub_type: 2000,
            sent_ts: 1_700_020_300,
            sort_seq: 4,
            outgoing: false,
            recalled: false,
            text: "[发起转账 ￥60.00] 车费".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: serde_json::json!({
                "content": "<msg><appmsg><type>2000</type><wcpayinfo><paysubtype>1</paysubtype><feedesc><![CDATA[￥60.00]]></feedesc><pay_memo><![CDATA[车费]]></pay_memo><transferid><![CDATA[tr_to_owner]]></transferid><payer_username><![CDATA[wxid_alice]]></payer_username><receiver_username><![CDATA[wxid_owner]]></receiver_username></wcpayinfo></appmsg></msg>"
            })
            .to_string(),
            attachments: vec![],
        }),
        IngestRecord::Transfer(TransferInput {
            transfer_id: "tr_to_owner".into(),
            kind: "transfer".into(),
            room_id: Some("group_team@chatroom".into()),
            payer: None,
            receiver: None,
            server_id: Some(204),
            status_code: Some(3),
            begin_ts: Some(1_700_020_300),
            modified_ts: None,
            raw_json: None,
        }),
    ])?;
    drop(db);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = web::build_router(tmp.path().to_path_buf())?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = reqwest::Client::new();

    // 1. /api/transfers excludes third-party group transfers and backfills XML fields + refund status.
    let tr: serde_json::Value = client
        .get(format!("http://{addr}/api/transfers?kind=transfer"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(tr["total"], 2);
    assert_eq!(tr["summary"]["in_count"], 1);
    assert_eq!(tr["summary"]["in_sum_cents"], 6000);
    assert_eq!(tr["summary"]["out_count"], 1);
    assert_eq!(tr["summary"]["out_sum_cents"], 1000);
    assert_eq!(tr["summary"]["by_currency"]["CNY"]["in_sum_cents"], 6000);
    assert_eq!(tr["summary"]["by_currency"]["CNY"]["out_sum_cents"], 1000);

    let items = tr["items"].as_array().unwrap();
    assert!(items.iter().all(|x| x["transfer_id"] != "tr_third_party"));

    let refund = items.iter().find(|x| x["transfer_id"] == "tr_ios_refund").unwrap();
    assert_eq!(refund["direction"], "out");
    assert_eq!(refund["payer_is_self"], true);
    assert_eq!(refund["receiver_is_self"], false);
    assert_eq!(refund["receiver_name"], "Bob");
    assert_eq!(refund["status_text"], "已退还");

    let recv = items.iter().find(|x| x["transfer_id"] == "tr_to_owner").unwrap();
    assert_eq!(recv["direction"], "in");
    assert_eq!(recv["payer_is_self"], false);
    assert_eq!(recv["receiver_is_self"], true);
    assert_eq!(recv["payer_name"], "阿丽");
    assert_eq!(recv["status_text"], "已收款");

    // 2. /api/ledger/summary count matches personal transfers only (excludes third-party).
    #[cfg(feature = "ledger")]
    {
        let sum: serde_json::Value = client
            .get(format!("http://{addr}/api/ledger/summary"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(sum["counts"]["transfers"], 2);
    }

    // 3. Group chat messages still carry full transfer_info for third-party initiate & receipt bubbles.
    let msgs: serde_json::Value = client
        .get(format!("http://{addr}/api/rooms/group_team%40chatroom/messages"))
        .send()
        .await?
        .json()
        .await?;
    let arr = msgs.as_array().unwrap();

    let init_msg = arr.iter().find(|m| m["server_id"] == 201).unwrap();
    assert_eq!(init_msg["transfer_info"]["direction"], "other");
    assert_eq!(init_msg["transfer_info"]["payer_name"], "阿丽");
    assert_eq!(init_msg["transfer_info"]["receiver_name"], "Bob");
    assert_eq!(init_msg["transfer_info"]["status_text"], "已收款");

    let rcpt_msg = arr.iter().find(|m| m["server_id"] == 202).unwrap();
    assert_eq!(rcpt_msg["transfer_info"]["direction"], "other");
    assert_eq!(rcpt_msg["transfer_info"]["pay_subtype"], "3");
    assert_eq!(rcpt_msg["transfer_info"]["payer_name"], "阿丽");
    assert_eq!(rcpt_msg["transfer_info"]["receiver_name"], "Bob");
    assert_eq!(rcpt_msg["transfer_info"]["status_text"], "已收款");

    let ref_msg = arr.iter().find(|m| m["server_id"] == 203).unwrap();
    assert_eq!(ref_msg["transfer_info"]["direction"], "out");
    assert_eq!(ref_msg["transfer_info"]["payer_is_self"], true);
    assert_eq!(ref_msg["transfer_info"]["receiver_name"], "Bob");
    assert_eq!(ref_msg["transfer_info"]["status_text"], "已退还");

    Ok(())
}

#[tokio::test]
async fn p0_snapshot_stream_fts5_without_tantivy_and_tantivy_filter_only() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "wxid_me")?;

    db.ingest_batch(&[
        IngestRecord::Contact(ContactInput {
            handle: "room_alpha".into(),
            kind: "person".into(),
            nickname: Some("Alpha".into()),
            ..Default::default()
        }),
        IngestRecord::Contact(ContactInput {
            handle: "room_beta".into(),
            kind: "person".into(),
            nickname: Some("Beta".into()),
            ..Default::default()
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_alpha:1".into(),
            source_key: None,
            room_id: "room_alpha".into(),
            sender: "room_alpha".into(),
            server_id: Some(1),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_100,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "alpha hello".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_beta:2".into(),
            source_key: None,
            room_id: "room_beta".into(),
            sender: "room_beta".into(),
            server_id: Some(2),
            msg_type: 49,
            sub_type: 6,
            sent_ts: 1_700_000_200,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "[文件] report.pdf".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "file".into(),
                blob_sha256: None,
                thumb_sha256: None,
                quality: "none".into(),
                filename: Some("report.pdf".into()),
                duration_ms: None,
                width: None,
                height: None,
                bytes: None,
                mime: None,
            }],
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:test:1:1".into(),
            publisher_id: "gh_pub".into(),
            publisher_name: Some("TestPub".into()),
            title: Some("SQLite FTS5 Independence".into()),
            author: None,
            published_ts: Some(1_700_000_300),
            canonical_url: "https://mp.weixin.qq.com/s/test".into(),
            capture_state: "complete".into(),
            html_sha256: None,
            body_text: "Articles search works without Tantivy".into(),
            assets: std::collections::BTreeMap::new(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Moment(MomentInput {
            tid: "mom_tag_1".into(),
            author: "room_alpha".into(),
            posted_ts: 1_700_000_400,
            text: "Weekend hike".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: None,
            likes_json: None,
            comments_json: None,
            raw_xml: "<TimelineObject/>".into(),
        }),
    ])?;

    // Annotate moment with a searchable tag and record a corrupt blob in local_state.
    let mom_id: i64 = db
        .conn()
        .query_row("SELECT id FROM moments WHERE tid = 'mom_tag_1'", [], |r| r.get(0))?;
    db.set_annotation("moment", mom_id, None, Some(&["AlpineTag".to_string()]))?;
    let mut state = db.load_local_state()?;
    let fake_corrupt = "a".repeat(64);
    state.corrupt_blobs.insert(fake_corrupt.clone());
    db.save_local_state(&state)?;
    drop(db);

    // Deliberately do NOT build Tantivy yet — FTS5 article & moment searches must still return 200.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = web::build_router(tmp.path().to_path_buf())?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = reqwest::Client::new();

    let art_resp = client
        .get(format!("http://{addr}/api/articles/search?q=Independence"))
        .send()
        .await?;
    assert_eq!(art_resp.status(), 200);
    let art_json: serde_json::Value = art_resp.json().await?;
    assert_eq!(art_json["total"], 1);

    let mom_resp = client
        .get(format!("http://{addr}/api/moments/search?q=AlpineTag"))
        .send()
        .await?;
    assert_eq!(mom_resp.status(), 200);
    let mom_json: serde_json::Value = mom_resp.json().await?;
    assert_eq!(
        mom_json["total"], 1,
        "moments_fts must index moment tags even without Tantivy"
    );

    // Trigger a write through WriteActor (pin room) so WriteActor opens and holds write.lock,
    // then verify GET /api/admin/maintenance/snapshot streams a valid SQLite DB without deadlocking!
    let pin_resp = client
        .post(format!("http://{addr}/api/rooms/room_alpha/pin"))
        .json(&serde_json::json!({ "pinned": true }))
        .send()
        .await?;
    assert_eq!(pin_resp.status(), 200);

    let snap_resp = client
        .get(format!("http://{addr}/api/admin/maintenance/snapshot"))
        .send()
        .await?;
    assert_eq!(snap_resp.status(), 200);
    assert_eq!(
        snap_resp
            .headers()
            .get("x-wx-db-corrupt-blobs")
            .and_then(|v| v.to_str().ok()),
        Some(fake_corrupt.as_str())
    );
    let snap_bytes = snap_resp.bytes().await?;
    assert!(
        snap_bytes.starts_with(b"SQLite format 3\0"),
        "streamed snapshot must be a valid SQLite database header"
    );
    let snap_file = tmp.path().join("verified-snap.db");
    std::fs::write(&snap_file, &snap_bytes)?;
    let snap_conn = rusqlite::Connection::open_with_flags(
        &snap_file,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let msg_cnt: i64 = snap_conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
    assert_eq!(msg_cnt, 2);

    // Now trigger Tantivy rebuild through the admin endpoint and verify empty-text filter-only
    // search works via Tantivy (including `room`, `kind=file`, and disjunctive `room_stats` facet).
    let reb = client
        .post(format!("http://{addr}/api/admin/maintenance/rebuild"))
        .send()
        .await?;
    assert_eq!(reb.status(), 200);

    let room_only: serde_json::Value = client
        .get(format!("http://{addr}/api/search?room=room_alpha"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(room_only["total"], 1);
    assert_eq!(room_only["facets"]["room"]["room_alpha"], 1);
    assert_eq!(room_only["facets"]["room"]["room_beta"], 1);

    let file_only: serde_json::Value = client
        .get(format!("http://{addr}/api/search?kind=file"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(file_only["total"], 1);
    assert_eq!(file_only["hits"][0]["room_id"], "room_beta");

    Ok(())
}

#[tokio::test]
async fn article_fetcher_skips_svg_extracts_cgi_data_and_retries_intermittent_verify() -> Result<()>
{
    use axum::http::header;
    let verify_flaky = Arc::new(AtomicBool::new(true));
    let verify_flaky_srv = Arc::clone(&verify_flaky);
    let svg_requests = Arc::new(AtomicUsize::new(0));
    let svg_requests_srv = Arc::clone(&svg_requests);
    let real_img_requests = Arc::new(AtomicUsize::new(0));
    let real_img_requests_srv = Arc::clone(&real_img_requests);
    let base_holder: Arc<std::sync::OnceLock<String>> = Arc::new(std::sync::OnceLock::new());
    let base_for_srv = Arc::clone(&base_holder);

    let app = Router::new()
        .route(
            "/article-svg",
            get({
                let base = Arc::clone(&base_for_srv);
                move || {
                    let b = base.get().unwrap().clone();
                    async move {
                        (
                            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                            format!(
                                r#"<!DOCTYPE html><html><body><div id="js_article"><h1 id="activity-name">SVG Article</h1>
                                   <div id="js_content">
                                     <p>正文内容</p>
                                     <img data-src="{b}/mmbiz_svg/icon/640?wx_fmt=svg">
                                     <img data-src="{b}/img-surprise-svg.png">
                                     <img data-src="{b}/img-real.png#imgIndex=0">
                                     <img data-src="{b}/img-real.png#imgIndex=1">
                                   </div></div></body></html>"#
                            ),
                        )
                    }
                }
            }),
        )
        .route(
            "/article-gallery-cgi",
            get({
                let base = Arc::clone(&base_for_srv);
                move || {
                    let b = base.get().unwrap().clone();
                    async move {
                        (
                            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                            format!(
                                r#"<!DOCTYPE html><html><head>
                                     <meta property="og:url" content="https://mp.weixin.qq.com/s/gallery-1" />
                                   </head><body>
                                     <div id="js_article" class="rich_media"></div>
                                     <script>
                                       window.cgiDataNew = {{
                                         nick_name: '小绿书号',
                                         title: '图文标题',
                                         content_noencode: '第一段\x0a第二段',
                                         item_show_type: '8' * 1,
                                         picture_page_info_list: [
                                           {{ cdn_url: '{b}/img-real.png', width: '800' * 1 }}
                                         ]
                                       }};
                                     </script>
                                   </body></html>"#
                            ),
                        )
                    }
                }
            }),
        )
        .route(
            "/article-video-5",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    r#"<!DOCTYPE html><html><head>
                         <meta property="og:url" content="https://mp.weixin.qq.com/s/video-5" />
                       </head><body>
                         <div id="js_article" class="rich_media"></div>
                         <script>window.cgiDataNew = { item_show_type: '5' * 1 };</script>
                       </body></html>"#,
                )
            }),
        )
        .route(
            "/article-verify-flaky",
            get(move || {
                let flaky = Arc::clone(&verify_flaky_srv);
                async move {
                    if flaky.swap(false, Ordering::SeqCst) {
                        (
                            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                            r#"<!DOCTYPE html><html><body>
                                 <div class="weui-msg"></div>
                                 <script>var PAGE_MID='mmbizwap:secitptpage/verify.html';</script>
                               </body></html>"#,
                        )
                    } else {
                        (
                            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                            r#"<!DOCTYPE html><html><body><div id="js_article">
                                 <h1 id="activity-name">Recovered Article</h1>
                                 <div id="js_content"><p>偶发验证恢复后的完整正文。</p></div>
                               </div></body></html>"#,
                        )
                    }
                }
            }),
        )
        .route(
            "/mmbiz_svg/icon/640",
            get(move || {
                let hits = Arc::clone(&svg_requests_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        [(header::CONTENT_TYPE, "image/svg+xml")],
                        "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
                    )
                }
            }),
        )
        .route(
            "/img-surprise-svg.png",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/svg+xml")],
                    "  <svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
                )
            }),
        )
        .route(
            "/img-real.png",
            get(move || {
                let hits = Arc::clone(&real_img_requests_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    ([(header::CONTENT_TYPE, "image/png")], minimal_png())
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let base = format!("http://{addr}");
    base_holder.set(base.clone()).unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "owner_test")?;
    let now_s = wx_db::db::now_ms() / 1000;
    let records = vec![
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:fix:svg:1".into(),
            publisher_id: "gh_fix".into(),
            publisher_name: None,
            title: Some("SVG Article".into()),
            author: None,
            published_ts: Some(now_s - 10),
            canonical_url: format!("{base}/article-svg"),
            capture_state: "pending".into(),
            html_sha256: None,
            body_text: String::new(),
            assets: Default::default(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:fix:cgi8:1".into(),
            publisher_id: "gh_fix".into(),
            publisher_name: None,
            title: Some("Gallery CGI".into()),
            author: None,
            published_ts: Some(now_s - 20),
            canonical_url: format!("{base}/article-gallery-cgi"),
            capture_state: "pending".into(),
            html_sha256: None,
            body_text: String::new(),
            assets: Default::default(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:fix:vid5:1".into(),
            publisher_id: "gh_fix".into(),
            publisher_name: None,
            title: Some("Video 5".into()),
            author: None,
            published_ts: Some(now_s - 30),
            canonical_url: format!("{base}/article-video-5"),
            capture_state: "pending".into(),
            html_sha256: None,
            body_text: String::new(),
            assets: Default::default(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:fix:verify:1".into(),
            publisher_id: "gh_fix".into(),
            publisher_name: None,
            title: Some("Verify Flaky".into()),
            author: None,
            published_ts: Some(now_s - 40),
            canonical_url: format!("{base}/article-verify-flaky"),
            capture_state: "pending".into(),
            html_sha256: None,
            body_text: String::new(),
            assets: Default::default(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
    ];
    db.ingest_batch(&records)?;
    drop(db);

    let policy = FetchPolicy {
        allowed_hosts: vec!["127.0.0.1".into()],
        allow_private_ips: true,
        min_delay_ms: 0,
        max_delay_ms: 0,
        ..Default::default()
    };
    let root = tmp.path();

    // Round 1 (ScheduledCapture picks newest 2: article-svg & article-gallery-cgi).
    let r1 = fetch::fetch_pending_with_commit(
        root,
        &policy,
        2,
        fetch::FetchSelection::ScheduledCapture,
        |apply| async move { apply(&mut ArchiveDb::open(root)?) },
    )
    .await?;
    assert_eq!(r1.attempted, 2);
    assert_eq!(r1.completed, 2);
    assert_eq!(r1.partial, 0);
    // Decorative `/mmbiz_svg/` URL was never requested over HTTP, and `#imgIndex=0/1`
    // duplicates in article-svg only issued one image HTTP request (+1 for article-gallery-cgi).
    assert_eq!(svg_requests.load(Ordering::SeqCst), 0);
    assert_eq!(real_img_requests.load(Ordering::SeqCst), 2);

    let db = ArchiveDb::open_readonly(root)?;
    let svg_id: i64 = db.conn().query_row(
        "SELECT id FROM articles WHERE canonical_key = 'mp:fix:svg:1'",
        [],
        |r| r.get(0),
    )?;
    let rendered_svg = render::render_offline(&db, svg_id)?;
    assert_eq!(rendered_svg.capture_state, "complete");
    assert_eq!(rendered_svg.asset_count, 2);
    assert_eq!(rendered_svg.safe_html.matches("/blob/").count(), 2);

    let cgi_id: i64 = db.conn().query_row(
        "SELECT id FROM articles WHERE canonical_key = 'mp:fix:cgi8:1'",
        [],
        |r| r.get(0),
    )?;
    let rendered_cgi = render::render_offline(&db, cgi_id)?;
    assert_eq!(rendered_cgi.capture_state, "complete");
    assert_eq!(rendered_cgi.publisher_name.as_deref(), Some("小绿书号"));
    assert_eq!(rendered_cgi.asset_count, 1);
    assert!(rendered_cgi.safe_html.contains("/blob/"));
    assert!(rendered_cgi.safe_html.contains("第一段"));
    drop(db);

    // Round 2 (picks article-video-5 & article-verify-flaky).
    let r2 = fetch::fetch_pending_with_commit(
        root,
        &policy,
        2,
        fetch::FetchSelection::ScheduledCapture,
        |apply| async move { apply(&mut ArchiveDb::open(root)?) },
    )
    .await?;
    assert_eq!(r2.attempted, 2);
    assert_eq!(r2.failed, 1);
    assert_eq!(r2.blocked, 1);
    assert!(r2.source_paused);

    // Video template is permanently exhausted (attempts = 6) with `video_template` reason;
    // flaky verify is backed off (attempts = 1) with `verify_script` reason.
    let db = ArchiveDb::open(root)?;
    let (vid_id, vid_att, vid_err): (i64, i64, Option<String>) = db.conn().query_row(
        "SELECT a.id, fs.attempts, fs.last_error FROM article_fetch_state fs JOIN articles a ON a.id = fs.article_id
         WHERE a.canonical_key = 'mp:fix:vid5:1'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(vid_att, 6);
    assert_eq!(vid_err.as_deref(), Some("video_template"));
    let rendered_vid = render::render_offline(&db, vid_id)?;
    assert_eq!(
        rendered_vid.failure_reason.as_deref(),
        Some("video_template")
    );
    let (verify_id, verify_err): (i64, Option<String>) = db.conn().query_row(
        "SELECT a.id, fs.last_error FROM articles a
         JOIN article_fetch_state fs ON fs.article_id = a.id
         WHERE a.canonical_key = 'mp:fix:verify:1' AND a.capture_state = 'blocked'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(verify_err.as_deref(), Some("verify_script"));
    // Simulate backoff elapsed for the flaky verify article; scheduled capture retries it
    // (using a fresh request gate to simulate the 5-minute intermittent pause elapsing).
    db.conn().execute(
        "UPDATE article_fetch_state SET next_retry_ms = 0 WHERE article_id = ?1",
        [verify_id],
    )?;
    drop(db);

    let policy_after_pause = FetchPolicy {
        allowed_hosts: vec!["127.0.0.1".into()],
        allow_private_ips: true,
        min_delay_ms: 0,
        max_delay_ms: 0,
        ..Default::default()
    };
    let r3 = fetch::fetch_pending_with_commit(
        root,
        &policy_after_pause,
        2,
        fetch::FetchSelection::ScheduledCapture,
        |apply| async move { apply(&mut ArchiveDb::open(root)?) },
    )
    .await?;
    // Only the flaky verify article is retried (the permanently exhausted video template is skipped).
    assert_eq!(r3.attempted, 1);
    assert_eq!(r3.completed, 1);
    assert_eq!(r3.failed, 0);

    Ok(())
}

#[tokio::test]
async fn web_search_smart_default_exact_mode_quotes_fallback_and_punctuation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "smart_web")?;
    db.ingest_batch(&[
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r1:1".into(),
            source_key: None,
            room_id: "r1".into(),
            sender: "wxid_a".into(),
            server_id: Some(1),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_100,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "报销发票请今天提交".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r1:2".into(),
            source_key: None,
            room_id: "r1".into(),
            sender: "wxid_a".into(),
            server_id: Some(2),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_200,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "报销的发票已经发给财务了".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r1:3".into(),
            source_key: None,
            room_id: "r1".into(),
            sender: "wxid_a".into(),
            server_id: Some(3),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_300,
            sort_seq: 3,
            outgoing: false,
            recalled: false,
            text: "身份证扫描件已归档".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
    ])?;
    search::rebuild(&db)?;
    drop(db);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = web::build_router(dir.path().to_path_buf())?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let client = reqwest::Client::new();

    // 1. Default Smart mode matches both exact & inserted char, ranking exact #1.
    let smart: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "报销发票")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(smart["mode"], "smart");
    assert_eq!(smart["fallback"], false);
    assert_eq!(smart["total"], 2);
    assert_eq!(smart["hits"][0]["msg_key"], "srv:r1:1");
    assert_eq!(smart["hits"][1]["msg_key"], "srv:r1:2");

    // 2. Explicit `mode=exact` matches only exact literal phrase.
    let exact: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "报销发票"), ("mode", "exact")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(exact["mode"], "exact");
    assert_eq!(exact["total"], 1);
    assert_eq!(exact["hits"][0]["msg_key"], "srv:r1:1");

    // 3. Quoted phrase in default Smart mode stays strictly exact.
    let quoted: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "\"报销发票\"")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(quoted["total"], 1);
    assert_eq!(quoted["hits"][0]["msg_key"], "srv:r1:1");

    // 4. 3-char typo (`身分证`) triggers automatic fallback and matches `/api/search/counts`.
    let fb: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "身分证")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(fb["fallback"], true);
    assert_eq!(fb["total"], 1);
    assert_eq!(fb["hits"][0]["msg_key"], "srv:r1:3");

    let fb_counts: serde_json::Value = client
        .get(format!("http://{addr}/api/search/counts"))
        .query(&[("q", "身分证")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(fb_counts["messages"], 1);

    // 5. Query with trailing punctuation succeeds with HTTP 200 in default Smart mode.
    let punct: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "报销发票？")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(punct["total"], 2);

    handle.abort();
    Ok(())
}

#[tokio::test]
async fn web_semantic_hybrid_search_embed_cache_purge_and_degradation() -> Result<()> {
    use axum::{routing::post, Json as AxumJson};

    // Deterministic mock OpenAI `/v1/embeddings` server mapping conceptual clusters onto
    // orthogonal 1024-dim vectors (truncated to MRL 512d by `wx-db`) even with zero lexical overlap.
    let embed_calls = Arc::new(AtomicUsize::new(0));
    let embed_calls_srv = Arc::clone(&embed_calls);
    let mock_embed_app = Router::new().route(
        "/v1/embeddings",
        post(move |AxumJson(payload): AxumJson<serde_json::Value>| {
            let calls = Arc::clone(&embed_calls_srv);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let inputs = payload["input"].as_array().cloned().unwrap_or_default();
                let data: Vec<serde_json::Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(idx, val)| {
                        let s = val.as_str().unwrap_or("");
                        let mut vec = vec![0.01f32; 1024];
                        if s.contains("日本")
                            || s.contains("酒店")
                            || s.contains("东京")
                            || s.contains("Hyatt")
                        {
                            for x in &mut vec[0..128] {
                                *x = 1.0;
                            }
                        } else if s.contains("体检")
                            || s.contains("指标")
                            || s.contains("尿酸")
                            || s.contains("脂肪肝")
                        {
                            for x in &mut vec[128..256] {
                                *x = 1.0;
                            }
                        } else if s.contains("死机")
                            || s.contains("黑屏")
                            || s.contains("电脑坏了")
                        {
                            for x in &mut vec[256..384] {
                                *x = 1.0;
                            }
                        } else if s.contains("感冒") || s.contains("布洛芬") {
                            for x in &mut vec[384..448] {
                                *x = 1.0;
                            }
                        } else {
                            for x in &mut vec[448..512] {
                                *x = 1.0;
                            }
                        }
                        serde_json::json!({ "index": idx, "embedding": vec })
                    })
                    .collect();
                AxumJson(serde_json::json!({ "object": "list", "data": data }))
            }
        }),
    );

    let embed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let embed_addr = embed_listener.local_addr()?;
    let embed_handle = tokio::spawn(async move {
        let _ = axum::serve(embed_listener, mock_embed_app).await;
    });

    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "semantic_web")?;
    let old_ts = (wx_db::db::now_ms() / 1000) - 7200; // sealed > 15 min ago
    db.ingest_batch(&[
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r_travel:1".into(),
            source_key: None,
            room_id: "r_travel".into(),
            sender: "wxid_a".into(),
            server_id: Some(1),
            msg_type: 1,
            sub_type: 0,
            sent_ts: old_ts,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "东京新宿 Hyatt 订好了，离地铁站很近".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r_work:2".into(),
            source_key: None,
            room_id: "r_work".into(),
            sender: "wxid_b".into(),
            server_id: Some(2),
            msg_type: 1,
            sub_type: 0,
            sent_ts: old_ts + 10,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "报销发票请明天交财务".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        // Merged forward whose `text` is only the generic title (`群聊的聊天记录`).
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r_fwd:3".into(),
            source_key: None,
            room_id: "r_fwd".into(),
            sender: "wxid_a".into(),
            server_id: Some(3),
            msg_type: 49,
            sub_type: 19,
            sent_ts: old_ts + 20,
            sort_seq: 3,
            outgoing: false,
            recalled: false,
            text: "群聊的聊天记录".into(),
            reply_to_key: None,
            forwarded_json: Some(
                serde_json::json!([
                    {"sender": "A", "text": "发烧先吃布洛芬退热"},
                    {"sender": "B", "text": "多喝温水休息"}
                ])
                .to_string(),
            ),
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        // Short multi-turn sealed window where the first tied anchor turn is generic (`这下好了`).
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r_short:4".into(),
            source_key: None,
            room_id: "r_short".into(),
            sender: "wxid_a".into(),
            server_id: Some(4),
            msg_type: 1,
            sub_type: 0,
            sent_ts: old_ts + 30,
            sort_seq: 4,
            outgoing: false,
            recalled: false,
            text: "这下好了".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r_short:5".into(),
            source_key: None,
            room_id: "r_short".into(),
            sender: "wxid_a".into(),
            server_id: Some(5),
            msg_type: 1,
            sub_type: 0,
            sent_ts: old_ts + 32,
            sort_seq: 5,
            outgoing: false,
            recalled: false,
            text: "电脑坏了".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:r_short:6".into(),
            source_key: None,
            room_id: "r_short".into(),
            sender: "wxid_a".into(),
            server_id: Some(6),
            msg_type: 1,
            sub_type: 0,
            sent_ts: old_ts + 35,
            sort_seq: 6,
            outgoing: false,
            recalled: false,
            text: "黑屏了".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:sem:1:1".into(),
            publisher_id: "pub_med".into(),
            publisher_name: Some("健康笔记".into()),
            title: Some("代谢健康科普".into()),
            author: None,
            published_ts: Some(old_ts),
            canonical_url: "https://mp.weixin.qq.com/s/sem1".into(),
            capture_state: "complete".into(),
            html_sha256: None,
            body_text: "尿酸偏高和轻度脂肪肝人群日常饮食与作息调整建议。".into(),
            assets: Default::default(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Moment(MomentInput {
            tid: "mom_sem_1".into(),
            author: "wxid_a".into(),
            posted_ts: old_ts,
            text: "医生说今年尿酸偏高要多喝水少熬夜".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: None,
            likes_json: None,
            comments_json: None,
            raw_xml: String::new(),
        }),
    ])?;
    search::rebuild(&db)?;
    let travel_msg_id: i64 = db.conn().query_row(
        "SELECT id FROM messages WHERE msg_key = 'srv:r_travel:1'",
        [],
        |r| r.get(0),
    )?;
    drop(db);

    let embed_cfg = wx_db::embed::EmbedConfig {
        endpoint: wx_db::embed::EmbedConfig::normalize_endpoint(&format!("http://{embed_addr}")),
        api_key: None,
        model: "Qwen3-Embedding-0.6B".into(),
        dims: 512,
        query_prefix: wx_db::embed::EmbedConfig::default_query_prefix("Qwen3-Embedding-0.6B"),
    };
    let app = web::build_router_with_config(
        dir.path().to_path_buf(),
        web::WebConfig {
            embed: Some(embed_cfg),
            ..Default::default()
        },
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let web_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let client = reqwest::Client::new();

    // 1. Trigger incremental semantic build via admin endpoint and confirm /api/status reports it.
    let emb_rep: serde_json::Value = client
        .post(format!("http://{addr}/api/admin/maintenance/embed"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(emb_rep["embedded_chunks"], 6);
    assert_eq!(emb_rep["dims"], 512);

    let status: serde_json::Value = client
        .get(format!("http://{addr}/api/status"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(status["vector"]["present"], true);
    assert_eq!(status["vector"]["chunk_count"], 6);

    // 2. Semantic recall with ZERO shared characters (`去日本住的酒店` -> `东京新宿 Hyatt 订好了`).
    let calls_before = embed_calls.load(Ordering::SeqCst);
    let sem_msg: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "去日本住的酒店")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(sem_msg["total"], 1);
    assert_eq!(sem_msg["hits"][0]["msg_key"], "srv:r_travel:1");
    assert_eq!(sem_msg["hits"][0]["semantic"], true);
    assert_eq!(embed_calls.load(Ordering::SeqCst), calls_before + 1);

    // 3. Overview search for the SAME query hits the LRU query-vector cache (0 extra GPU calls!).
    let ov: serde_json::Value = client
        .get(format!("http://{addr}/api/search/overview"))
        .query(&[("q", "去日本住的酒店")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(ov["messages"]["hits"][0]["msg_key"], "srv:r_travel:1");
    assert_eq!(embed_calls.load(Ordering::SeqCst), calls_before + 1);

    // 4. Exact mode & quoted phrase stay strictly literal (0 semantic hits).
    let exact: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "去日本住的酒店"), ("mode", "exact")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(exact["total"], 0);

    let quoted: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "\"去日本住的酒店\"")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(quoted["total"], 0);

    // 5. Semantic recall across Articles and Moments (`体检指标异常` -> `尿酸偏高/脂肪肝`).
    let art: serde_json::Value = client
        .get(format!("http://{addr}/api/articles/search"))
        .query(&[("q", "体检指标异常")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(art["total"], 1);
    assert_eq!(art["hits"][0]["canonical_key"], "mp:sem:1:1");
    assert_eq!(art["hits"][0]["semantic"], true);

    let mom: serde_json::Value = client
        .get(format!("http://{addr}/api/moments/search"))
        .query(&[("q", "体检指标异常")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(mom["total"], 1);
    assert_eq!(mom["hits"][0]["tid"], "mom_sem_1");
    assert_eq!(mom["hits"][0]["semantic"], true);

    // 5b. Pure semantic merged-forward hit surfaces forwarded dialogue + forward_title,
    //     and short multi-turn window hit combines neighboring turns (`这下好了 · 电脑坏了 · 黑屏了`).
    let fwd_sem: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "感冒吃药")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(fwd_sem["hits"][0]["msg_key"], "srv:r_fwd:3");
    assert_eq!(fwd_sem["hits"][0]["semantic"], true);
    assert_eq!(fwd_sem["hits"][0]["snippets"][0]["kind"], "forward");
    assert_eq!(fwd_sem["hits"][0]["forward_title"], "群聊的聊天记录");
    assert!(fwd_sem["hits"][0]["snippets"][0]["text"]
        .as_str()
        .unwrap_or("")
        .contains("布洛芬"));

    let short_sem: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "设备死机维修")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(short_sem["hits"][0]["msg_key"], "srv:r_short:4");
    assert_eq!(short_sem["hits"][0]["semantic"], true);
    let short_text = short_sem["hits"][0]["snippets"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        short_text.contains("这下好了")
            && short_text.contains("电脑坏了")
            && short_text.contains("黑屏了"),
        "expected combined multi-turn window excerpt, got {short_text:?}"
    );

    // 6. True purge immediately tombstones & erases vector slot.
    let purge_resp = client
        .post(format!("http://{addr}/api/purge-record"))
        .json(&serde_json::json!({
            "kind": "message",
            "id": travel_msg_id,
            "block_rescan": false,
        }))
        .send()
        .await?;
    assert_eq!(purge_resp.status(), 200);

    let after_purge: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "去日本住的酒店")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(after_purge["total"], 0);

    // 7. Graceful degradation when embedding endpoint goes offline: lexical search still returns 200.
    embed_handle.abort();
    let _ = embed_handle.await;
    let degraded: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "报销的发票")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(degraded["total"], 1);
    assert_eq!(degraded["hits"][0]["msg_key"], "srv:r_work:2");

    web_handle.abort();
    Ok(())
}

#[tokio::test]
async fn web_search_day_facets_timezone_and_disjunctive_filtering() -> Result<()> {
    // Exact UTC timestamps straddling midnight and the 2026-03 / 2026-04 month boundary:
    // - ts_late_mar:  2026-03-31 20:00:00 UTC -> 2026-04-01 at tz=+480, 2026-03-31 at tz=0/-300
    // - ts_early_apr: 2026-04-01 02:00:00 UTC -> 2026-04-01 at tz=+480/0, 2026-03-31 at tz=-300
    // - ts_apr_02:    2026-04-02 10:00:00 UTC -> 2026-04-02 at tz=+480/0/-300
    let ts_late_mar = 1_774_987_200i64;
    let ts_early_apr = 1_775_008_800i64;
    let ts_apr_02 = 1_775_124_000i64;
    let ts_apr_02_start = 1_775_088_000i64; // 2026-04-02 00:00:00 UTC
    let ts_apr_03_start = 1_775_174_400i64; // 2026-04-03 00:00:00 UTC
    let ts_apr_04_start = 1_775_260_800i64; // 2026-04-04 00:00:00 UTC
    let ts_apr_05_start = 1_775_347_200i64; // 2026-04-05 00:00:00 UTC

    let seed_archive = |root: &std::path::Path, build_index: bool| -> Result<i64> {
        let mut db = ArchiveDb::init(root, "wxid_me")?;
        db.ingest_batch(&[
            IngestRecord::Contact(ContactInput {
                handle: "wxid_alice".into(),
                kind: "person".into(),
                nickname: Some("Alice".into()),
                remark: Some("林知夏".into()),
                ..Default::default()
            }),
            IngestRecord::Contact(ContactInput {
                handle: "room_tz".into(),
                kind: "group".into(),
                nickname: Some("时区测试群".into()),
                ..Default::default()
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room_tz:1".into(),
                source_key: None,
                room_id: "room_tz".into(),
                sender: "wxid_alice".into(),
                server_id: Some(1),
                msg_type: 1,
                sub_type: 0,
                sent_ts: ts_late_mar,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "星云计划 跨零点消息".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room_tz:2".into(),
                source_key: None,
                room_id: "room_tz".into(),
                sender: "wxid_me".into(),
                server_id: Some(2),
                msg_type: 1,
                sub_type: 0,
                sent_ts: ts_early_apr,
                sort_seq: 2,
                outgoing: true,
                recalled: false,
                text: "星云计划 早间同步".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:room_tz:3".into(),
                source_key: None,
                room_id: "room_tz".into(),
                sender: "wxid_alice".into(),
                server_id: Some(3),
                msg_type: 1,
                sub_type: 0,
                sent_ts: ts_apr_02,
                sort_seq: 3,
                outgoing: false,
                recalled: false,
                text: "星云计划 次日复盘".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:s:tz-demo".into(),
                publisher_id: "gh_tz".into(),
                publisher_name: Some("时区周刊".into()),
                title: Some("时区边界文章".into()),
                author: None,
                published_ts: Some(ts_late_mar),
                canonical_url: "https://mp.weixin.qq.com/s/tz-demo".into(),
                capture_state: "complete".into(),
                html_sha256: None,
                body_text: "跨零点正文".into(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: None,
                ref_item_index: 0,
            }),
            IngestRecord::Moment(MomentInput {
                tid: "mom_tz_1".into(),
                author: "wxid_alice".into(),
                posted_ts: ts_late_mar,
                text: "跨零点动态".into(),
                location: None,
                link_title: Some("时区边界文章".into()),
                link_url: Some("https://mp.weixin.qq.com/s/tz-demo".into()),
                media_json: None,
                likes_json: None,
                comments_json: None,
                raw_xml: "<TimelineObject/>".into(),
            }),
            IngestRecord::Transfer(TransferInput {
                transfer_id: "tr_tz_1".into(),
                kind: "transfer".into(),
                room_id: Some("room_tz".into()),
                payer: Some("wxid_alice".into()),
                receiver: Some("wxid_me".into()),
                server_id: None,
                status_code: Some(3),
                begin_ts: Some(ts_late_mar),
                modified_ts: None,
                raw_json: None,
            }),
        ])?;

        let m1_id: i64 = db.conn().query_row(
            "SELECT id FROM messages WHERE msg_key = 'srv:room_tz:1'",
            [],
            |r| r.get(0),
        )?;
        let m3_id: i64 = db.conn().query_row(
            "SELECT id FROM messages WHERE msg_key = 'srv:room_tz:3'",
            [],
            |r| r.get(0),
        )?;
        let art_id: i64 = db.conn().query_row(
            "SELECT id FROM articles WHERE canonical_key = 'mp:s:tz-demo'",
            [],
            |r| r.get(0),
        )?;
        db.set_annotation("message", m1_id, None, Some(&["里程碑".to_string()]))?;
        db.set_annotation("message", m3_id, None, Some(&["里程碑".to_string()]))?;
        if build_index {
            search::rebuild(&db)?;
        }
        Ok(art_id)
    };

    let tmp_sql = tempfile::tempdir()?;
    seed_archive(tmp_sql.path(), false)?;
    let tmp_idx = tempfile::tempdir()?;
    let art_id = seed_archive(tmp_idx.path(), true)?;

    let client = reqwest::Client::new();

    // 1. SQLite fallback path (no Tantivy index built yet): disjunctive day/month facets under tz=480.
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let router = web::build_router(tmp_sql.path().to_path_buf())?;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
        });

        let sql_room: serde_json::Value = client
            .get(format!("http://{addr}/api/search"))
            .query(&[
                ("room", "room_tz"),
                ("after", &ts_apr_02_start.to_string()),
                ("before", &ts_apr_03_start.to_string()),
                ("tz", "480"),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(sql_room["total"], 1);
        assert_eq!(
            sql_room["facets"]["day"],
            serde_json::json!({ "2026-04-01": 2, "2026-04-02": 1 })
        );
        assert_eq!(
            sql_room["facets"]["month"],
            serde_json::json!({ "2026-04": 3 })
        );

        let sql_tag: serde_json::Value = client
            .get(format!("http://{addr}/api/search"))
            .query(&[("tag", "里程碑"), ("tz", "480")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(sql_tag["total"], 2);
        assert_eq!(
            sql_tag["facets"]["day"],
            serde_json::json!({ "2026-04-01": 1, "2026-04-02": 1 })
        );
        assert_eq!(
            sql_tag["facets"]["month"],
            serde_json::json!({ "2026-04": 2 })
        );

        let _ = tx.send(());
        let _ = handle.await;
    }

    // 2. Tantivy indexed path: verify tz=0, tz=+480, tz=-300, disjunctive windows, tag+text, and overview.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = web::build_router(tmp_idx.path().to_path_buf())?;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });

    // UTC (tz=0)
    let utc_res: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "星云计划"), ("tz", "0")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(utc_res["total"], 3);
    assert_eq!(
        utc_res["facets"]["day"],
        serde_json::json!({ "2026-03-31": 1, "2026-04-01": 1, "2026-04-02": 1 })
    );
    assert_eq!(
        utc_res["facets"]["month"],
        serde_json::json!({ "2026-03": 1, "2026-04": 2 })
    );

    // UTC+8 (tz=480): 2026-03-31 20:00 UTC shifts across midnight into 2026-04-01.
    let plus8_res: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "星云计划"), ("tz", "480")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(plus8_res["total"], 3);
    assert_eq!(
        plus8_res["facets"]["day"],
        serde_json::json!({ "2026-04-01": 2, "2026-04-02": 1 })
    );
    assert_eq!(
        plus8_res["facets"]["month"],
        serde_json::json!({ "2026-04": 3 })
    );

    // UTC-5 (tz=-300): 2026-04-01 02:00 UTC shifts back across midnight into 2026-03-31.
    let minus5_res: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "星云计划"), ("tz", "-300")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(minus5_res["total"], 3);
    assert_eq!(
        minus5_res["facets"]["day"],
        serde_json::json!({ "2026-03-31": 2, "2026-04-02": 1 })
    );
    assert_eq!(
        minus5_res["facets"]["month"],
        serde_json::json!({ "2026-03": 2, "2026-04": 1 })
    );

    // Disjunctive facets.day when after/before narrows hits to a single day.
    let narrowed: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[
            ("q", "星云计划"),
            ("after", &ts_apr_02_start.to_string()),
            ("before", &ts_apr_03_start.to_string()),
            ("tz", "480"),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(narrowed["total"], 1);
    assert_eq!(
        narrowed["facets"]["day"],
        serde_json::json!({ "2026-04-01": 2, "2026-04-02": 1 })
    );
    assert_eq!(
        narrowed["facets"]["month"],
        serde_json::json!({ "2026-04": 3 })
    );

    // Disjunctive facets.day still populated even when the narrowed window has 0 hits.
    let empty_window: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[
            ("q", "星云计划"),
            ("after", &ts_apr_04_start.to_string()),
            ("before", &ts_apr_05_start.to_string()),
            ("tz", "480"),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(empty_window["total"], 0);
    assert_eq!(
        empty_window["facets"]["day"],
        serde_json::json!({ "2026-04-01": 2, "2026-04-02": 1 })
    );

    // Tagged text search with a 0-hit date window keeps disjunctive day/month facets.
    let tagged_empty: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[
            ("q", "星云计划"),
            ("tag", "里程碑"),
            ("after", &ts_apr_04_start.to_string()),
            ("before", &ts_apr_05_start.to_string()),
            ("tz", "480"),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(tagged_empty["total"], 0);
    assert_eq!(
        tagged_empty["facets"]["day"],
        serde_json::json!({ "2026-04-01": 1, "2026-04-02": 1 })
    );

    // facets=false skips facets.day.
    let no_facets: serde_json::Value = client
        .get(format!("http://{addr}/api/search"))
        .query(&[("q", "星云计划"), ("tz", "480"), ("facets", "false")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(no_facets["total"], 3);
    assert!(no_facets["facets"]["day"].as_object().unwrap().is_empty());

    // /api/search/overview with facets=true&tz=480 returns populated messages.facets.day + facet_titles.
    let ov_facets: serde_json::Value = client
        .get(format!("http://{addr}/api/search/overview"))
        .query(&[("q", "星云计划"), ("facets", "true"), ("tz", "480")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(
        ov_facets["messages"]["facets"]["day"],
        serde_json::json!({ "2026-04-01": 2, "2026-04-02": 1 })
    );
    assert_eq!(
        ov_facets["messages"]["facets"]["month"],
        serde_json::json!({ "2026-04": 3 })
    );
    assert_eq!(ov_facets["messages"]["facet_titles"]["room_tz"], "时区测试群");

    // Default /api/search/overview keeps fast no-facet path.
    let ov_default: serde_json::Value = client
        .get(format!("http://{addr}/api/search/overview"))
        .query(&[("q", "星云计划"), ("tz", "480")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(ov_default["messages"]["facets"]["day"]
        .as_object()
        .unwrap()
        .is_empty());

    // Empty-text /api/search/overview shifts moments/articles/ledger month_facets by tz
    // and hydrates moment article_id.
    let ov_empty: serde_json::Value = client
        .get(format!("http://{addr}/api/search/overview"))
        .query(&[("after", "1774915200"), ("tz", "480")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(ov_empty["moments"]["month_facets"]["2026-04"], 1);
    assert_eq!(ov_empty["articles"]["month_facets"]["2026-04"], 1);
    assert_eq!(ov_empty["ledger"]["month_facets"]["2026-04"], 1);
    assert_eq!(ov_empty["moments"]["hits"][0]["article_id"], art_id);

    let _ = tx.send(());
    let _ = handle.await;
    Ok(())
}

#[tokio::test]
async fn web_saved_searches_scope_validation_and_new_count() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "wxid_me")?;

    let old_png = minimal_png();
    let new_png = {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 120, 255, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        buf.into_inner()
    };
    let (old_img_sha, old_img_len) = objects::put_bytes(db.paths(), &old_png)?;
    let (new_img_sha, new_img_len) = objects::put_bytes(db.paths(), &new_png)?;
    let (file_sha, file_len) = objects::put_bytes(db.paths(), b"pdf-report-content")?;

    let ts_old = 1_700_000_500i64;
    let ts_seen = 1_700_001_000i64;

    db.ingest_batch(&[
        IngestRecord::Contact(ContactInput {
            handle: "wxid_peer".into(),
            kind: "person".into(),
            nickname: Some("Peer".into()),
            remark: Some("林知夏".into()),
            ..Default::default()
        }),
        IngestRecord::Contact(ContactInput {
            handle: "room_s".into(),
            kind: "group".into(),
            nickname: Some("项目群".into()),
            ..Default::default()
        }),
        // Older image message (before ts_seen)
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_s:1".into(),
            source_key: None,
            room_id: "room_s".into(),
            sender: "wxid_peer".into(),
            server_id: Some(1),
            msg_type: 3,
            sub_type: 0,
            sent_ts: ts_old,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "[图片]".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "original".into(),
                blob_sha256: Some(old_img_sha),
                thumb_sha256: None,
                bytes: Some(old_img_len),
                mime: Some("image/png".into()),
                filename: None,
                duration_ms: None,
                width: Some(2),
                height: Some(2),
            }],
        }),
        // New plain text message
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_s:2".into(),
            source_key: None,
            room_id: "room_s".into(),
            sender: "wxid_peer".into(),
            server_id: Some(2),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_002_100,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "项目周报汇总".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }),
        // New image message with OCR text
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_s:3".into(),
            source_key: None,
            room_id: "room_s".into(),
            sender: "wxid_peer".into(),
            server_id: Some(3),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_700_002_200,
            sort_seq: 3,
            outgoing: false,
            recalled: false,
            text: "[图片]".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "original".into(),
                blob_sha256: Some(new_img_sha.clone()),
                thumb_sha256: None,
                bytes: Some(new_img_len),
                mime: Some("image/png".into()),
                filename: None,
                duration_ms: None,
                width: Some(2),
                height: Some(2),
            }],
        }),
        // New file message
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_s:4".into(),
            source_key: None,
            room_id: "room_s".into(),
            sender: "wxid_me".into(),
            server_id: Some(4),
            msg_type: 49,
            sub_type: 6,
            sent_ts: 1_700_002_300,
            sort_seq: 4,
            outgoing: true,
            recalled: false,
            text: "[文件] 项目周报.pdf".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "file".into(),
                quality: "original".into(),
                blob_sha256: Some(file_sha),
                thumb_sha256: None,
                bytes: Some(file_len),
                mime: Some("application/pdf".into()),
                filename: Some("项目周报.pdf".into()),
                duration_ms: None,
                width: None,
                height: None,
            }],
        }),
        // New transfer message + transfer record
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_s:5".into(),
            source_key: None,
            room_id: "room_s".into(),
            sender: "wxid_peer".into(),
            server_id: Some(5),
            msg_type: 49,
            sub_type: 2000,
            sent_ts: 1_700_002_600,
            sort_seq: 5,
            outgoing: false,
            recalled: false,
            text: "[发起转账 ￥99.00] 项目周报差旅".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: serde_json::json!({
                "content": "<msg><appmsg><type>2000</type><wcpayinfo><feedesc>￥99.00</feedesc><pay_memo>项目周报差旅</pay_memo><paysubtype>1</paysubtype><transferid>tr_new</transferid></wcpayinfo></appmsg></msg>"
            })
            .to_string(),
            attachments: vec![],
        }),
        IngestRecord::Transfer(TransferInput {
            transfer_id: "tr_old".into(),
            kind: "transfer".into(),
            room_id: Some("room_s".into()),
            payer: Some("wxid_peer".into()),
            receiver: Some("wxid_me".into()),
            server_id: None,
            status_code: Some(3),
            begin_ts: Some(ts_old),
            modified_ts: None,
            raw_json: None,
        }),
        IngestRecord::Transfer(TransferInput {
            transfer_id: "tr_new".into(),
            kind: "transfer".into(),
            room_id: Some("room_s".into()),
            payer: Some("wxid_peer".into()),
            receiver: Some("wxid_me".into()),
            server_id: Some(5),
            status_code: Some(3),
            begin_ts: Some(1_700_002_600),
            modified_ts: None,
            raw_json: None,
        }),
        // Moments: 1 old, 2 new
        IngestRecord::Moment(MomentInput {
            tid: "mom_old".into(),
            author: "wxid_peer".into(),
            posted_ts: ts_old,
            text: "旧动态 项目周报".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: None,
            likes_json: None,
            comments_json: None,
            raw_xml: "<TimelineObject/>".into(),
        }),
        IngestRecord::Moment(MomentInput {
            tid: "mom_new_1".into(),
            author: "wxid_peer".into(),
            posted_ts: 1_700_002_400,
            text: "新动态一 项目周报".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: None,
            likes_json: None,
            comments_json: None,
            raw_xml: "<TimelineObject/>".into(),
        }),
        IngestRecord::Moment(MomentInput {
            tid: "mom_new_2".into(),
            author: "wxid_peer".into(),
            posted_ts: 1_700_002_450,
            text: "新动态二 项目周报".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: None,
            likes_json: None,
            comments_json: None,
            raw_xml: "<TimelineObject/>".into(),
        }),
        // Articles: 1 old, 1 new
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:saved:old".into(),
            publisher_id: "gh_proj".into(),
            publisher_name: Some("项目笔记".into()),
            title: Some("旧文章 项目周报".into()),
            author: None,
            published_ts: Some(ts_old),
            canonical_url: "https://mp.weixin.qq.com/s/saved-old".into(),
            capture_state: "complete".into(),
            html_sha256: None,
            body_text: "旧正文".into(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:saved:new".into(),
            publisher_id: "gh_proj".into(),
            publisher_name: Some("项目笔记".into()),
            title: Some("新文章 项目周报".into()),
            author: None,
            published_ts: Some(1_700_002_500),
            canonical_url: "https://mp.weixin.qq.com/s/saved-new".into(),
            capture_state: "complete".into(),
            html_sha256: None,
            body_text: "新正文 项目周报详情".into(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
    ])?;

    db.update_blob_enrichment(
        &new_img_sha,
        Some("发票金额 520 元"),
        None,
        None,
        Some("test-ocr"),
    )?;
    search::rebuild(&db)?;
    drop(db);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = web::build_router(tmp.path().to_path_buf())?;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });
    let client = reqwest::Client::new();

    // 1. Invalid scopes are rejected with 400 Bad Request and do not persist.
    for bad_scope in ["bogus", "ARTICLES", "message"] {
        let resp = client
            .post(format!("http://{addr}/api/saved-searches"))
            .json(&serde_json::json!({
                "name": "bad",
                "q": "项目周报",
                "filters": { "scope": bad_scope }
            }))
            .send()
            .await?;
        assert_eq!(resp.status(), 400, "scope {bad_scope} should return 400");
    }
    let empty_list: serde_json::Value = client
        .get(format!("http://{addr}/api/saved-searches"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(empty_list.as_array().unwrap().len(), 0);

    // 2. Create saved searches across every scope + edge cases, verify POST & PATCH round-trip.
    let cases: Vec<(&str, &str, serde_json::Value, Option<&str>, u64)> = vec![
        (
            "s_msg",
            "项目周报",
            serde_json::json!({ "scope": "messages" }),
            Some("messages"),
            3,
        ),
        (
            "s_img_empty",
            "",
            serde_json::json!({ "scope": "images" }),
            Some("images"),
            1,
        ),
        (
            "s_img_ocr",
            "发票金额",
            serde_json::json!({ "scope": "images" }),
            Some("images"),
            1,
        ),
        (
            "s_img_conflict",
            "",
            serde_json::json!({ "scope": "images", "kind": "body" }),
            Some("images"),
            0,
        ),
        (
            "s_file",
            "",
            serde_json::json!({ "scope": "files" }),
            Some("files"),
            1,
        ),
        (
            "s_file_conflict",
            "",
            serde_json::json!({ "scope": "files", "kind": "ocr" }),
            Some("files"),
            0,
        ),
        (
            "s_art",
            "项目周报",
            serde_json::json!({ "scope": "  articles  " }),
            Some("articles"),
            1,
        ),
        (
            "s_art_sender",
            "项目周报",
            serde_json::json!({ "scope": "articles", "sender": "wxid_peer" }),
            Some("articles"),
            0,
        ),
        (
            "s_mom",
            "项目周报",
            serde_json::json!({ "scope": "moments" }),
            Some("moments"),
            2,
        ),
        (
            "s_mom_room",
            "项目周报",
            serde_json::json!({ "scope": "moments", "room": "room_s" }),
            Some("moments"),
            0,
        ),
        (
            "s_ledger",
            "差旅",
            serde_json::json!({ "scope": "ledger" }),
            Some("ledger"),
            1,
        ),
        (
            "s_contacts",
            "林知夏",
            serde_json::json!({ "scope": "contacts" }),
            Some("contacts"),
            0,
        ),
        (
            "s_all",
            "项目周报",
            serde_json::json!({ "scope": "all" }),
            Some("all"),
            7, // 3 messages + 2 moments + 1 article + 1 transfer (no double counting)
        ),
        (
            "s_blank_scope",
            "项目周报",
            serde_json::json!({ "scope": "   " }),
            None,
            7,
        ),
        (
            "s_closed_window",
            "项目周报",
            serde_json::json!({ "scope": "all", "before": ts_seen }),
            Some("all"),
            0,
        ),
    ];

    for (name, q, filters, expected_scope, _) in &cases {
        let create_resp = client
            .post(format!("http://{addr}/api/saved-searches"))
            .json(&serde_json::json!({
                "name": name,
                "q": q,
                "filters": filters,
            }))
            .send()
            .await?;
        assert_eq!(create_resp.status(), 201, "create {name}");
        let created: serde_json::Value = create_resp.json().await?;
        assert_eq!(
            created["filters"].get("scope").and_then(|v| v.as_str()),
            *expected_scope,
            "POST round-trip scope for {name}"
        );
        let id = created["id"].as_i64().unwrap();
        let patched: serde_json::Value = client
            .patch(format!("http://{addr}/api/saved-searches/{id}"))
            .json(&serde_json::json!({ "last_seen_ts": ts_seen }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(
            patched["filters"].get("scope").and_then(|v| v.as_str()),
            *expected_scope,
            "PATCH round-trip scope for {name}"
        );
    }

    // 3. Verify GET /api/saved-searches returns persisted scope and accurate scope-aware new_count.
    let list: serde_json::Value = client
        .get(format!("http://{addr}/api/saved-searches"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let rows = list.as_array().unwrap();
    assert_eq!(rows.len(), cases.len());
    for (name, _, _, expected_scope, expected_count) in &cases {
        let row = rows
            .iter()
            .find(|r| r["name"] == *name)
            .unwrap_or_else(|| panic!("missing saved search {name}"));
        assert_eq!(
            row["filters"].get("scope").and_then(|v| v.as_str()),
            *expected_scope,
            "GET round-trip scope for {name}"
        );
        assert_eq!(
            row["new_count"].as_u64(),
            Some(*expected_count),
            "scope-aware new_count for {name}"
        );
    }

    let _ = tx.send(());
    let _ = handle.await;
    Ok(())
}


