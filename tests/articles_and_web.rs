use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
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
        ArchiveDb, ArticleInput, AttachmentInput, ContactInput, IngestRecord, MessageInput,
        MomentInput, TransferInput,
    },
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
    let img_flag = Arc::clone(&img_online);
    let png_clone = png.clone();
    let mock_app = Router::new()
        .route(
            "/article-ok",
            get(move || {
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

    // 2. Initialize archive and seed 3 pending articles + 1 image message for enrichment.
    let tmp = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(tmp.path(), "owner")?;
    let (img_sha, img_len) = objects::put_bytes(db.paths(), &png)?;

    db.ingest_batch(&[
        IngestRecord::Contact(ContactInput {
            handle: "wxid_u1".into(),
            kind: "person".into(),
            alias_id: None,
            nickname: Some("小一".into()),
            remark: Some("陈一".into()),
            avatar_sha256: Some(img_sha.clone()),
            announcement: None,
            labels_json: None,
            room_nicknames: vec![],
            raw_json: None,
        }),
        IngestRecord::Contact(ContactInput {
            handle: "room_a".into(),
            kind: "group".into(),
            alias_id: None,
            nickname: Some("核心讨论群".into()),
            remark: None,
            avatar_sha256: Some(img_sha.clone()),
            announcement: Some("欢迎新人".into()),
            labels_json: None,
            room_nicknames: vec![],
            raw_json: None,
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
            canonical_url: format!("{base}/article-captcha"),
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

    let policy = FetchPolicy {
        allowed_hosts: vec!["127.0.0.1".into()],
        allow_private_ips: true,
        min_delay_ms: 0,
        max_delay_ms: 0,
        ..Default::default()
    };

    // Pass 1: image returns 503 -> article 1 becomes `partial`, article 2 `blocked`, article 3 `deleted`.
    let r1 = fetch::fetch_pending(&mut db, &policy, 10).await?;
    assert_eq!(r1.partial, 1);
    assert_eq!(r1.blocked, 1);
    assert_eq!(r1.deleted, 1);

    // Pass 2: image comes online -> article 1 retries ONLY missing image and upgrades to `complete`!
    img_online.store(true, Ordering::SeqCst);
    let r2 = fetch::fetch_pending(&mut db, &policy, 10).await?;
    assert_eq!(r2.completed, 1);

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
            min_bytes: 1,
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
    assert!(home.text().await?.contains("wx-db Archive"));

    let st: serde_json::Value = client
        .get(format!("http://{web_addr}/api/status"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(st["messages"], 1);
    assert_eq!(st["articles_total"], 4); // 3 seeded + 1 url:-keyed MHTML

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
    assert_eq!(rooms_json[0]["announcement"], "欢迎新人");
    assert_eq!(rooms_json[0]["avatar_sha256"], img_sha);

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
    assert_eq!(transfers_json.as_array().unwrap().len(), 1);

    Ok(())
}
