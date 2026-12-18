use wx_db::articles::extract::{
    extract, Completeness, Document, DocumentKind, GapKind, ImageRole, NodeKind, MAX_IMAGES,
    MAX_INPUT_BYTES, MAX_OUTPUT_NODES, MAX_URL_BYTES, PARSER_VERSION,
};

fn wechat_page(head_extra: &str, body_inner: &str) -> Vec<u8> {
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8">
  <title>Fallback Page Title</title>
  <meta property="og:title" content="OG Title">
  <meta property="og:url" content="https://mp.weixin.qq.com/s/synthetic-id">
  <meta property="og:description" content="Synthetic description">
  <link rel="canonical" href="https://mp.weixin.qq.com/s/synthetic-id">
  {head_extra}
</head>
<body>
  <div id="js_article" class="rich_media">
    <div class="rich_media_area_primary">
      <h1 class="rich_media_title" id="activity-name">Synthetic Article Title</h1>
      <div id="meta_content">
        <span class="rich_media_meta rich_media_meta_text" id="js_author_name">Lin</span>
        <a class="rich_media_meta rich_media_meta_nickname" id="js_name">Signal Desk</a>
        <em id="publish_time">2026-12-15 09:30</em>
      </div>
      {body_inner}
      <a id="js_view_source" href="https://example.org/original?ref=1">Read Original</a>
    </div>
  </div>
</body>
</html>"#
    )
    .into_bytes()
}

#[test]
fn af01_long_article_preserves_order_metadata_and_roundtrips_json() {
    let middle: String = (0..25)
        .map(|i| format!("<section><p>Middle paragraph number {i} with enough detail to make this a full-length synthetic article.</p></section>"))
        .collect();
    let html = wechat_page(
        "",
        &format!(
            r#"<div class="rich_media_content" id="js_content" style="visibility: hidden;">
                <h2>Opening Section</h2>
                <p>Beginning sentence with <a href="https://example.org/ref?a=1&amp;b=2">a reference</a> and
                   wrapped source whitespace.</p>
                {middle}
                <p>Closing sentence<br>on a deliberate break.</p>
                <script>var secret_script_body = "NEVER EXTRACT THIS";</script>
               </div>"#
        ),
    );

    let doc = extract(&html).unwrap();
    assert_eq!(doc.parser_version, PARSER_VERSION);
    assert_eq!(doc.kind, DocumentKind::RichText);
    assert_eq!(doc.completeness, Completeness::Extracted);
    assert_eq!(doc.title.as_deref(), Some("Synthetic Article Title"));
    let byline = doc.byline.as_ref().unwrap();
    assert_eq!(byline.author.as_deref(), Some("Lin"));
    assert_eq!(byline.publisher.as_deref(), Some("Signal Desk"));
    assert_eq!(byline.published_at.as_deref(), Some("2026-12-15 09:30"));
    assert_eq!(doc.hints.body_source.as_deref(), Some("#js_content"));
    assert_eq!(
        doc.hints.read_original_url.as_deref(),
        Some("https://example.org/original?ref=1")
    );
    assert!(!doc.hints.truncated_by_caps);
    assert!(doc.gaps.is_empty());

    assert_eq!(doc.nodes[0].id, "n0");
    assert_eq!(doc.nodes[0].kind, NodeKind::Heading);
    assert_eq!(doc.nodes[0].level, Some(2));
    assert_eq!(doc.nodes[0].text, "Opening Section");

    assert_eq!(
        doc.nodes[1].text,
        "Beginning sentence with a reference and wrapped source whitespace."
    );
    assert_eq!(doc.nodes[1].links, vec!["https://example.org/ref?a=1&b=2"]);
    assert_eq!(doc.nodes[14].text, "Middle paragraph number 12 with enough detail to make this a full-length synthetic article.");
    assert_eq!(
        doc.nodes.last().unwrap().text,
        "Closing sentence\non a deliberate break."
    );
    assert!(doc
        .nodes
        .iter()
        .all(|n| !n.text.contains("NEVER EXTRACT THIS")));

    let json = serde_json::to_string(&doc).unwrap();
    let roundtrip: Document = serde_json::from_str(&json).unwrap();
    assert_eq!(doc, roundtrip);
}

#[test]
fn af02_short_post_is_extracted_not_rejected() {
    let html = wechat_page(
        "",
        r#"<div id="js_content"><p>今日停电通知：14:00 恢复。</p></div>"#,
    );
    let doc = extract(&html).unwrap();
    assert_eq!(doc.kind, DocumentKind::ShortText);
    assert_eq!(doc.completeness, Completeness::Extracted);
    assert_eq!(doc.nodes.len(), 1);
    assert_eq!(doc.nodes[0].text, "今日停电通知：14:00 恢复。");
    assert!(doc.gaps.is_empty());
}

#[test]
fn af03_gallery_without_conventional_body_retains_ordered_images_and_caption() {
    let html = wechat_page(
        "",
        r#"<div id="js_image_content" class="wx_img_swiper">
             <div class="swiper_item_img" data-src="https://img.example.test/g1.jpg?fmt=jpeg"></div>
             <img data-src="https://img.example.test/g2.jpg" src="data:image/svg+xml,<svg/>" alt="Second frame">
             <div class="swiper_item_img" style="background-image: url('https://img.example.test/g3.jpg')"></div>
           </div>
           <div id="js_text_desc">Three frames from the field survey.</div>"#,
    );

    let doc = extract(&html).unwrap();
    assert_eq!(doc.kind, DocumentKind::Gallery);
    assert_eq!(doc.completeness, Completeness::Extracted);
    assert_eq!(doc.hints.body_source.as_deref(), Some("#js_image_content"));
    assert_eq!(doc.images.len(), 3);
    assert_eq!(doc.images[0].slot, "gallery:0");
    assert_eq!(
        doc.images[0].url.as_deref(),
        Some("https://img.example.test/g1.jpg?fmt=jpeg")
    );
    assert_eq!(doc.images[1].slot, "gallery:1");
    assert_eq!(
        doc.images[1].url.as_deref(),
        Some("https://img.example.test/g2.jpg")
    );
    assert_eq!(doc.images[1].alt.as_deref(), Some("Second frame"));
    assert_eq!(doc.images[2].slot, "gallery:2");
    assert_eq!(
        doc.images[2].url.as_deref(),
        Some("https://img.example.test/g3.jpg")
    );
    assert!(doc
        .nodes
        .iter()
        .any(|n| n.kind == NodeKind::Paragraph && n.text == "Three frames from the field survey."));
}

#[test]
fn af04_and_af11_lazy_responsive_repeated_and_missing_images() {
    let html = wechat_page(
        "",
        r#"<div id="js_content">
             <p>Lead paragraph before repeated illustration.</p>
             <p><img src="data:image/svg+xml;base64,AAA"
                     data-src="https://img.example.test/shared.png?wx_fmt=png&amp;tp=webp"
                     srcset="https://img.example.test/shared-1x.png 1x, https://img.example.test/shared-2x.png 2x"
                     alt="Diagram A"></p>
             <p>Between images.</p>
             <figure>
               <img data-src="https://img.example.test/shared.png?wx_fmt=png&amp;tp=webp">
               <figcaption>Repeated diagram with caption</figcaption>
             </figure>
             <p><img src="data:image/gif;base64,R0lGODlhAQABAAAAACw=" alt="Unloaded lazy image"></p>
           </div>"#,
    );

    let doc = extract(&html).unwrap();
    assert_eq!(doc.kind, DocumentKind::RichText);
    assert_eq!(doc.completeness, Completeness::Partial);
    assert_eq!(doc.images.len(), 3);

    assert_eq!(doc.images[0].slot, "img:0");
    assert_eq!(
        doc.images[0].url.as_deref(),
        Some("https://img.example.test/shared.png?wx_fmt=png&tp=webp")
    );
    assert_eq!(doc.images[0].source.as_deref(), Some("data-src"));
    assert_eq!(
        doc.images[0].alternates,
        vec![
            "https://img.example.test/shared-1x.png",
            "https://img.example.test/shared-2x.png"
        ]
    );

    // Repeated URL keeps its own positional slot and distinct node_id.
    assert_eq!(doc.images[1].slot, "img:1");
    assert_eq!(doc.images[1].url, doc.images[0].url);
    assert_ne!(doc.images[1].node_id, doc.images[0].node_id);
    assert_eq!(
        doc.images[1].caption.as_deref(),
        Some("Repeated diagram with caption")
    );

    // Placeholder-only lazy image stays as an explicit slot with url: None and gap.
    assert_eq!(doc.images[2].slot, "img:2");
    assert_eq!(doc.images[2].url, None);
    assert!(doc
        .gaps
        .iter()
        .any(|g| g.kind == GapKind::MissingImageUrl && g.slot.as_deref() == Some("img:2")));
}

#[test]
fn af05_nested_quotes_tables_code_lists_and_unusual_unicode() {
    let html = wechat_page(
        "",
        "<div id=\"js_content\">\
           <blockquote>\
             <p>Outer quote with e\u{0301} and \u{1F469}\u{200D}\u{1F52C}</p>\
             <blockquote><p>Inner quote \u{200F}مرحبا\u{00A0}世界</p></blockquote>\
           </blockquote>\
           <table>\
             <tr><th>Col A</th><th>Col B</th></tr>\
             <tr><td>Row 1A</td><td>Row 1B</td></tr>\
           </table>\
           <pre><code>fn main() {\n    let x = 1;\n}</code></pre>\
           <ul><li>First<ul><li>Nested</li></ul></li></ul>\
         </div>",
    );

    let doc = extract(&html).unwrap();
    assert_eq!(doc.kind, DocumentKind::RichText);
    assert_eq!(doc.completeness, Completeness::Extracted);

    let q1 = doc
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Quote && n.depth == Some(1))
        .unwrap();
    assert_eq!(
        q1.text,
        "Outer quote with e\u{0301} and \u{1F469}\u{200D}\u{1F52C}"
    );
    let q2 = doc
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Quote && n.depth == Some(2))
        .unwrap();
    assert_eq!(q2.text, "Inner quote \u{200F}مرحبا\u{00A0}世界");

    let table = doc
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Table)
        .unwrap();
    assert_eq!(
        table.rows,
        vec![vec!["Col A", "Col B"], vec!["Row 1A", "Row 1B"]]
    );
    assert_eq!(table.text, "Col A | Col B\nRow 1A | Row 1B");

    let code = doc.nodes.iter().find(|n| n.kind == NodeKind::Code).unwrap();
    assert_eq!(code.text, "fn main() {\n    let x = 1;\n}");

    let items: Vec<_> = doc
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::ListItem)
        .collect();
    assert_eq!(items.len(), 2);
    assert_eq!((items[0].text.as_str(), items[0].depth), ("First", Some(1)));
    assert_eq!(
        (items[1].text.as_str(), items[1].depth),
        ("Nested", Some(2))
    );
}

#[test]
fn af06_article_discussing_access_prompts_is_not_misclassified() {
    let html = wechat_page(
        "",
        r#"<div id="js_content">
             <h2>How Archivers Handle Access Prompts</h2>
             <p>Sometimes a server replies with "环境异常", "安全验证", "此内容因违规无法查看", or "付费阅读" instead of an article.</p>
             <p>A parser must not classify a real article as a challenge or deletion notice merely because the prose discusses those phrases.</p>
           </div>"#,
    );

    let doc = extract(&html).unwrap();
    assert_eq!(doc.kind, DocumentKind::RichText);
    assert_eq!(doc.completeness, Completeness::Extracted);
    assert!(doc.notice.is_none());
    assert!(doc.gaps.is_empty());
    assert_eq!(doc.nodes.len(), 3);
}

#[test]
fn empty_verification_shell_does_not_hide_valid_article_content() {
    let html = wechat_page(
        "",
        r#"<div id="js_content"><p>Article body remains readable.</p></div>
           <div id="js_verify" hidden></div>
           <div class="weui-captcha" style="display: none"><!-- unused --></div>
           <img id="seccodeImage" src="" hidden>
           <script>const challengeTemplate = "环境异常 wappoc_appmsgcaptcha";</script>"#,
    );
    let doc = extract(&html).unwrap();
    assert_eq!(doc.kind, DocumentKind::ShortText);
    assert_eq!(doc.plain_text(), "Article body remains readable.");
    assert!(!doc.gaps.iter().any(|g| g.kind == GapKind::ChallengePage));
}

#[test]
fn explicit_verification_form_still_blocks_even_with_article_markup() {
    let html = wechat_page(
        "",
        r#"<div id="js_content"><p>Article preview.</p></div>
           <form method="post" action="/access/verify?token=redacted"><input name="code"></form>"#,
    );
    let doc = extract(&html).unwrap();
    assert_eq!(doc.kind, DocumentKind::Challenge);
    assert!(doc.nodes.is_empty());
    let encoded = serde_json::to_value(&doc).unwrap();
    assert_eq!(encoded["challenge_evidence"], "verification_form");
    assert_eq!(serde_json::from_value::<Document>(encoded).unwrap(), doc);
}

#[test]
fn af07_challenge_and_notice_take_precedence_and_never_become_body() {
    let challenge_html = r#"<!DOCTYPE html>
<html><head><title>Verify</title></head><body>
  <div id="js_content"><p>Stale template text that must not become body</p></div>
  <div id="js_verify" class="weui-msg">
    <h2 class="weui-msg__title">环境异常</h2>
    <p class="weui-msg__desc">当前环境异常，完成验证后即可继续访问</p>
  </div>
</body></html>"#
        .as_bytes();
    let doc = extract(challenge_html).unwrap();
    assert_eq!(doc.kind, DocumentKind::Challenge);
    assert_eq!(doc.completeness, Completeness::NoticeOnly);
    assert!(doc.nodes.is_empty());
    assert!(doc.images.is_empty());
    assert!(doc.notice.as_deref().unwrap().contains("环境异常"));
    assert!(doc.gaps.iter().any(|g| g.kind == GapKind::ChallengePage));

    let notice_html = r#"<!DOCTYPE html>
<html><head><title>Notice</title></head><body>
  <div id="js_content"><p>Ghost content</p></div>
  <div class="weui-msg">
    <h2 class="weui-msg__title">该内容已被发布者删除</h2>
  </div>
</body></html>"#
        .as_bytes();
    let doc = extract(notice_html).unwrap();
    assert_eq!(doc.kind, DocumentKind::Notice);
    assert_eq!(doc.completeness, Completeness::NoticeOnly);
    assert!(doc.nodes.is_empty());
    assert_eq!(doc.notice.as_deref(), Some("该内容已被发布者删除"));
    assert!(doc.gaps.iter().any(|g| g.kind == GapKind::NoticePage));
}

#[test]
fn af08_paywall_preview_is_labeled_and_not_extracted_complete() {
    let html = wechat_page(
        "",
        r#"<div id="js_content" class="rich_media_content">
             <p>Free preview opening paragraph for subscribers to inspect before paying.</p>
           </div>
           <div id="js_pay_area" class="pay_area">Pay to read the remaining 80%</div>"#,
    );

    let doc = extract(&html).unwrap();
    assert_eq!(doc.kind, DocumentKind::PaywallPreview);
    assert_eq!(doc.completeness, Completeness::PreviewOnly);
    assert_eq!(doc.nodes.len(), 1);
    assert!(doc.gaps.iter().any(|g| g.kind == GapKind::PaywallPreview));
}

#[test]
fn generic_document_and_scripts_never_become_article_body() {
    let generic = br#"<!DOCTYPE html>
<html><head><title>Plain Page</title></head>
<body>
  <p>Generic website paragraph</p>
  <script>var msg_title = "script fake"; var content = "do not extract";</script>
</body></html>"#;
    let doc = extract(generic).unwrap();
    assert_eq!(doc.kind, DocumentKind::Unrelated);
    assert_eq!(doc.completeness, Completeness::Unsupported);
    assert!(doc.nodes.is_empty());
    assert!(doc.images.is_empty());
    assert!(doc.gaps.iter().any(|g| g.kind == GapKind::MissingBody));

    let media_shell = wechat_page(
        "",
        r#"<div id="js_mp_video_container" class="mp_video_box"></div>"#,
    );
    let doc = extract(&media_shell).unwrap();
    assert_eq!(doc.kind, DocumentKind::UnsupportedTemplate);
    assert_eq!(doc.completeness, Completeness::Unsupported);
    assert!(doc.nodes.is_empty());
}

#[test]
fn embedded_media_and_oversize_url_report_explicit_gaps() {
    let long_url = format!(
        "https://img.example.test/{}",
        "a".repeat(MAX_URL_BYTES + 16)
    );
    let html = wechat_page(
        "",
        &format!(
            r#"<div id="js_content">
                 <p>Paragraph before media.</p>
                 <video poster="https://img.example.test/poster.jpg" title="Clip 1"></video>
                 <img data-src="{long_url}">
               </div>"#
        ),
    );
    let doc = extract(&html).unwrap();
    assert_eq!(doc.completeness, Completeness::Partial);
    assert_eq!(doc.images[0].role, ImageRole::Poster);
    assert_eq!(
        doc.images[0].url.as_deref(),
        Some("https://img.example.test/poster.jpg")
    );
    assert_eq!(doc.images[1].url, None);
    assert!(doc.gaps.iter().any(|g| g.kind == GapKind::UnsupportedMedia));
    assert!(doc.gaps.iter().any(|g| g.kind == GapKind::OversizeUrl));
}

#[test]
fn bounds_reject_oversize_utf8_hostile_nesting_and_cap_truncation() {
    let too_big = vec![b'a'; MAX_INPUT_BYTES + 1];
    assert!(extract(&too_big).is_err());
    assert!(extract(&[0xff, 0xfe]).is_err());

    // Hostile deep nesting rejected before Html::parse_document.
    let hostile = format!("{}{}", "<b><i>".repeat(1200), "</i></b>".repeat(1200));
    assert!(extract(hostile.as_bytes()).is_err());

    // Moderate depth exceeding MAX_DOM_DEPTH (128) truncates cleanly.
    let deep = wechat_page(
        "",
        &format!(
            "<div id=\"js_content\">{}<p>Too deep</p>{}</div>",
            "<div>".repeat(150),
            "</div>".repeat(150)
        ),
    );
    let doc = extract(&deep).unwrap();
    assert!(doc.hints.truncated_by_caps);
    assert!(doc.gaps.iter().any(|g| g.kind == GapKind::DepthLimit));

    // Image count cap truncates cleanly.
    let many_imgs: String = (0..(MAX_IMAGES + 10))
        .map(|i| format!(r#"<img data-src="https://img.example.test/{i}.jpg">"#))
        .collect();
    let doc = extract(&wechat_page(
        "",
        &format!(r#"<div id="js_content">{many_imgs}</div>"#),
    ))
    .unwrap();
    assert_eq!(doc.completeness, Completeness::Truncated);
    assert!(doc.hints.truncated_by_caps);
    assert_eq!(doc.images.len(), MAX_IMAGES);
    assert!(doc.gaps.iter().any(|g| g.kind == GapKind::ImageLimit));

    // Output node cap truncates cleanly.
    let many_ps: String = (0..(MAX_OUTPUT_NODES + 20))
        .map(|i| format!("<p>Item {i}</p>"))
        .collect();
    let doc = extract(&wechat_page(
        "",
        &format!(r#"<div id="js_content">{many_ps}</div>"#),
    ))
    .unwrap();
    assert_eq!(doc.completeness, Completeness::Truncated);
    assert!(doc.hints.truncated_by_caps);
    assert_eq!(doc.nodes.len(), MAX_OUTPUT_NODES);
    assert!(doc.gaps.iter().any(|g| g.kind == GapKind::OutputNodeLimit));
}
