use anyhow::Result;
use wx_db::push::{
    parse, CandidateOrigin, CandidateStatus, GapKind, HeadOutcome, PushShape, RedactionKind,
    RedactionMode, MAX_DEPTH, MAX_INPUT_BYTES, MAX_ITEMS,
};

#[test]
fn no_appmsg_media_and_sysmsg_are_explicitly_preserved() -> Result<()> {
    let push = parse(br#"<msg><img length="4096" hdlength="8192" /></msg>"#)?;
    assert_eq!(push.root_tag, "msg");
    assert_eq!(push.shape, PushShape::NoAppmsg);
    assert_eq!(push.head.outcome, HeadOutcome::None);
    assert!(push.candidates.is_empty());
    assert_eq!(push.counts.total_candidates, 0);
    assert!(push.scope.candidates_only);
    assert!(!push.scope.certifies_platform_coverage);
    assert!(push.gaps.iter().any(|g| g.kind == GapKind::NoAppmsg));

    let sys =
        parse(br#"<sysmsg type="revokemsg"><revokemsg><msgid>1</msgid></revokemsg></sysmsg>"#)?;
    assert_eq!(sys.root_tag, "sysmsg");
    assert_eq!(sys.shape, PushShape::NoAppmsg);
    assert!(sys.gaps.iter().any(|g| g.kind == GapKind::NoAppmsg));
    Ok(())
}

#[test]
fn outer_only_single_article_with_cdata_xml_entities_and_bom() -> Result<()> {
    let xml = "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<msg>
  <appmsg>
    <type>5</type>
    <title>R&amp;D <![CDATA[Notes <v2> & \"Quotes\"]]></title>
    <des>Summary &#38; details</des>
    <url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=100&amp;idx=1&amp;sn=abc123&amp;x_unknown=keep%20me</url>
    <thumburl><![CDATA[https://mmbiz.qpic.cn/mmbiz_jpg/cover1/0?wx_fmt=jpeg&custom=7]]></thumburl>
    <author>Lin</author>
    <pub_time>1734220800</pub_time>
    <sourceusername>gh_pub_001</sourceusername>
    <sourcedisplayname>Example Digest</sourcedisplayname>
  </appmsg>
</msg>";
    let push = parse(xml.as_bytes())?;
    assert_eq!(push.shape, PushShape::OuterOnly);
    assert_eq!(push.head.outcome, HeadOutcome::OuterOnly);
    assert_eq!(push.appmsg_type, Some(5));
    assert!(push.scope.candidates_only);
    assert!(!push.scope.certifies_platform_coverage);
    assert_eq!(push.counts.article_candidates, 1);
    assert_eq!(push.counts.url_bearing_candidates, 1);
    assert!(push.gaps.is_empty());

    let c = &push.candidates[0];
    assert_eq!(c.order, 0);
    assert_eq!(c.origin, CandidateOrigin::OuterAppmsg);
    assert_eq!(c.status, CandidateStatus::Article);
    assert_eq!(c.evidence_paths, vec!["msg/appmsg"]);
    assert_eq!(
        c.title
            .as_ref()
            .map(|v| (v.path.as_str(), v.value.as_str())),
        Some(("msg/appmsg/title", "R&D Notes <v2> & \"Quotes\""))
    );
    assert_eq!(
        c.summary.as_ref().map(|v| v.value.as_str()),
        Some("Summary & details")
    );
    assert_eq!(
        c.url.as_ref().map(|v| (v.path.as_str(), v.value.as_str())),
        Some((
            "msg/appmsg/url",
            "https://mp.weixin.qq.com/s?__biz=MzA1&mid=100&idx=1&sn=abc123&x_unknown=keep%20me"
        ))
    );
    assert_eq!(
        c.cover.as_ref().map(|v| v.value.as_str()),
        Some("https://mmbiz.qpic.cn/mmbiz_jpg/cover1/0?wx_fmt=jpeg&custom=7")
    );
    assert_eq!(c.author.as_ref().map(|v| v.value.as_str()), Some("Lin"));
    assert_eq!(
        c.pub_time.as_ref().map(|v| v.value.as_str()),
        Some("1734220800")
    );
    let pub_hint = push.publisher.as_ref().expect("publisher hint");
    assert_eq!(pub_hint.username.as_deref(), Some("gh_pub_001"));
    assert_eq!(pub_hint.display_name.as_deref(), Some("Example Digest"));
    Ok(())
}

#[test]
fn nested_only_mmreader_without_appmsg() -> Result<()> {
    let xml = br#"<msg>
  <mmreader>
    <publisher><username>gh_nested_pub</username><nickname>Nested Pub</nickname></publisher>
    <category type="20" count="2">
      <name>Nested Pub</name>
      <item>
        <itemshowtype>0</itemshowtype>
        <title>First</title>
        <url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=200&amp;idx=1&amp;sn=s1</url>
      </item>
      <item>
        <itemshowtype>8</itemshowtype>
        <title>Gallery Second</title>
        <url><![CDATA[https://mp.weixin.qq.com/s?__biz=MzA1&mid=200&idx=2&sn=s2&keep=yes]]></url>
      </item>
    </category>
  </mmreader>
</msg>"#;
    let push = parse(xml)?;
    assert_eq!(push.shape, PushShape::NestedOnly);
    assert_eq!(push.head.outcome, HeadOutcome::None);
    assert_eq!(push.categories[0].count_matches, Some(true));
    assert_eq!(push.counts.declared_category_positions, Some(2));
    assert_eq!(push.counts.article_candidates, 2);
    assert_eq!(
        push.candidates[0].evidence_paths,
        vec!["msg/mmreader/category[0]/item[0]"]
    );
    assert_eq!(
        push.candidates[1].evidence_paths,
        vec!["msg/mmreader/category[0]/item[1]"]
    );
    assert_eq!(push.candidates[1].item_show_type.as_deref(), Some("8"));
    assert!(push.gaps.is_empty());

    let bare = parse(br#"<mmreader><category count="1"><item><title>Solo</title><url>https://mp.weixin.qq.com/s/ABC123</url></item></category></mmreader>"#)?;
    assert_eq!(bare.shape, PushShape::NestedOnly);
    assert_eq!(
        bare.candidates[0].evidence_paths,
        vec!["mmreader/category[0]/item[0]"]
    );
    Ok(())
}

#[test]
fn duplicate_head_preserves_both_paths_and_reconciles_counts() -> Result<()> {
    let xml = br#"<msg>
  <appmsg>
    <type>5</type>
    <title>Head Article</title>
    <des>Outer digest fallback</des>
    <url>http://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=300&amp;idx=1&amp;sn=sig1&amp;chksm=aaa&amp;scene=0#wechat_redirect</url>
    <mmreader>
      <category type="20" count="2">
        <item>
          <title>Head Article</title>
          <url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=300&amp;idx=1&amp;sn=sig1&amp;chksm=bbb&amp;scene=38</url>
        </item>
        <item>
          <title>Second Article</title>
          <url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=300&amp;idx=2&amp;sn=sig2</url>
        </item>
      </category>
    </mmreader>
  </appmsg>
</msg>"#;
    let push = parse(xml)?;
    assert_eq!(push.shape, PushShape::OuterAndNested);
    assert_eq!(push.head.outcome, HeadOutcome::DuplicateHead);
    assert_eq!(push.head.outer_path.as_deref(), Some("msg/appmsg"));
    assert_eq!(
        push.head.matched_item_path.as_deref(),
        Some("msg/appmsg/mmreader/category[0]/item[0]")
    );
    assert_eq!(push.counts.total_candidates, 2);
    assert_eq!(push.counts.article_candidates, 2);
    assert_eq!(push.categories[0].count_matches, Some(true));

    let first = &push.candidates[0];
    assert_eq!(first.origin, CandidateOrigin::OuterAndNestedItem);
    assert_eq!(
        first.evidence_paths,
        vec!["msg/appmsg", "msg/appmsg/mmreader/category[0]/item[0]"]
    );
    assert_eq!(
        first.url.as_ref().map(|v| v.path.as_str()),
        Some("msg/appmsg/mmreader/category[0]/item[0]/url")
    );
    assert!(first
        .alternate_urls
        .iter()
        .any(|u| u.path == "msg/appmsg/url" && u.value.contains("chksm=aaa")));
    assert_eq!(
        first.summary.as_ref().map(|v| v.path.as_str()),
        Some("msg/appmsg/des")
    );

    let bridged = parse(
        br#"<msg><appmsg><type>5</type><url>https://mp.weixin.qq.com/s/SHORT_ALIAS</url>
      <mmreader><category count="1"><item>
        <title>Aliased Head</title>
        <url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=301&amp;idx=1&amp;sn=sig9</url>
        <shorturl>https://mp.weixin.qq.com/s/SHORT_ALIAS</shorturl>
      </item></category></mmreader></appmsg></msg>"#,
    )?;
    assert_eq!(bridged.head.outcome, HeadOutcome::DuplicateHead);
    assert_eq!(bridged.counts.article_candidates, 1);
    assert_eq!(
        bridged.candidates[0].evidence_paths,
        vec!["msg/appmsg", "msg/appmsg/mmreader/category[0]/item[0]"]
    );
    Ok(())
}

#[test]
fn distinct_head_keeps_outer_and_scoped_category_count() -> Result<()> {
    let xml = br#"<msg><appmsg><type>5</type>
      <title>Distinct Outer Head</title>
      <url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=400&amp;idx=1&amp;sn=head1</url>
      <mmreader><category type="20" count="2">
        <item><title>Two</title><url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=400&amp;idx=2&amp;sn=item2</url></item>
        <item><title>Three</title><url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=400&amp;idx=3&amp;sn=item3</url></item>
      </category></mmreader></appmsg></msg>"#;
    let push = parse(xml)?;
    assert_eq!(push.head.outcome, HeadOutcome::DistinctHead);
    assert_eq!(push.categories[0].count_matches, Some(true));
    assert_eq!(push.counts.article_candidates, 3);
    assert_eq!(push.candidates[0].origin, CandidateOrigin::OuterAppmsg);
    assert_eq!(push.candidates[0].order, 0);
    assert_eq!(push.candidates[1].order, 1);
    assert_eq!(push.candidates[2].order, 2);
    assert!(push.gaps.is_empty());
    Ok(())
}

#[test]
fn wrapper_head_profile_url_and_url_less_container() -> Result<()> {
    let profile = parse(br#"<msg><appmsg><type>5</type><title>Weekly Digest</title>
      <url>https://mp.weixin.qq.com/mp/profile_ext?action=home&amp;__biz=MzA1#wechat_redirect</url>
      <mmreader><category count="2">
        <item><title>A</title><url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=500&amp;idx=1&amp;sn=a</url></item>
        <item><title>B</title><url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=500&amp;idx=2&amp;sn=b</url></item>
      </category></mmreader></appmsg></msg>"#)?;
    assert_eq!(profile.head.outcome, HeadOutcome::Wrapper);
    assert_eq!(profile.counts.article_candidates, 2);
    assert!(profile.gaps.is_empty());

    let urlless = parse(
        br#"<msg><appmsg><type>5</type><title>Daily Reader</title>
      <mmreader><category count="1">
        <item><title>Real Post</title><url>https://mp.weixin.qq.com/s/REALPOST1</url></item>
      </category></mmreader></appmsg></msg>"#,
    )?;
    assert_eq!(urlless.head.outcome, HeadOutcome::Wrapper);
    assert_eq!(urlless.counts.article_candidates, 1);
    Ok(())
}

#[test]
fn unresolved_head_short_vs_long_and_unknown_param_conflict() -> Result<()> {
    let unbridged = parse(
        br#"<msg><appmsg><type>5</type><title>Maybe Same</title>
      <url>https://mp.weixin.qq.com/s/UNBRIDGED_SHORT</url>
      <mmreader><category count="1"><item>
        <title>Maybe Same</title>
        <url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=600&amp;idx=1&amp;sn=sig600</url>
      </item></category></mmreader></appmsg></msg>"#,
    )?;
    assert_eq!(unbridged.head.outcome, HeadOutcome::Unresolved);
    assert_eq!(unbridged.counts.article_candidates, 1);
    assert_eq!(unbridged.counts.ambiguous_candidates, 1);
    assert_eq!(unbridged.candidates[0].status, CandidateStatus::Ambiguous);
    assert!(unbridged
        .gaps
        .iter()
        .any(|g| g.kind == GapKind::AmbiguousHead));

    let conflict = parse(br#"<msg><appmsg><type>5</type><title>Param Check</title>
      <url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=601&amp;idx=1&amp;sn=sig601&amp;custom_x=alpha</url>
      <mmreader><category count="1"><item>
        <title>Param Check</title>
        <url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=601&amp;idx=1&amp;sn=sig601&amp;custom_x=beta</url>
      </item></category></mmreader></appmsg></msg>"#)?;
    assert_eq!(conflict.head.outcome, HeadOutcome::Unresolved);
    assert_eq!(
        conflict.candidates[0]
            .url
            .as_ref()
            .map(|v| v.value.as_str()),
        Some("https://mp.weixin.qq.com/s?__biz=MzA1&mid=601&idx=1&sn=sig601&custom_x=alpha")
    );
    assert_eq!(
        conflict.candidates[1]
            .url
            .as_ref()
            .map(|v| v.value.as_str()),
        Some("https://mp.weixin.qq.com/s?__biz=MzA1&mid=601&idx=1&sn=sig601&custom_x=beta")
    );
    Ok(())
}

#[test]
fn missing_item_url_count_mismatch_and_unknown_nodes() -> Result<()> {
    let xml = br#"<msg><appmsg><type>5</type><mmreader>
      <category type="20" count="3">
        <item><title>Has URL</title><url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=700&amp;idx=1&amp;sn=ok1</url></item>
        <item><title>Missing URL Item</title><custom_widget>opaque</custom_widget></item>
      </category>
      <unexpected_block>data</unexpected_block>
    </mmreader></appmsg></msg>"#;
    let push = parse(xml)?;
    assert_eq!(push.categories[0].count_matches, Some(false));
    assert_eq!(push.counts.declared_category_positions, Some(3));
    assert_eq!(push.counts.observed_nested_items, 2);
    assert_eq!(push.counts.article_candidates, 1);
    assert_eq!(push.counts.url_bearing_candidates, 1);
    assert_eq!(push.counts.missing_url_candidates, 1);
    assert_eq!(push.candidates[1].status, CandidateStatus::MissingUrl);
    assert!(push.gaps.iter().any(|g| g.kind == GapKind::CountMismatch));
    assert!(push
        .gaps
        .iter()
        .any(|g| g.kind == GapKind::MissingUrl
            && g.path == "msg/appmsg/mmreader/category[0]/item[1]"));
    assert!(push
        .unknown_nodes
        .contains(&"msg/appmsg/mmreader/category[0]/item[1]/custom_widget".into()));
    assert!(push
        .unknown_nodes
        .contains(&"msg/appmsg/mmreader/unexpected_block".into()));
    Ok(())
}

#[test]
fn service_notice_and_non_article_cards_never_become_articles() -> Result<()> {
    let service = parse(br#"<msg><appmsg><type>5</type>
      <title>Account Activity Alert</title>
      <url>https://mp.weixin.qq.com/mp/wappay?order=99&amp;unknown_ref=xyz</url>
      <mmreader>
        <template_header><title>Account Activity Alert</title></template_header>
        <template_detail><line_content><topline><value><word>CNY 42.00</word></value></topline></line_content></template_detail>
      </mmreader></appmsg></msg>"#)?;
    assert_eq!(service.shape, PushShape::NonArticleAppmsg);
    assert_eq!(service.head.outcome, HeadOutcome::ServiceOrNonArticle);
    assert_eq!(service.counts.article_candidates, 0);
    assert_eq!(service.counts.url_bearing_candidates, 0);
    assert_eq!(service.counts.non_article_entries, 1);
    assert_eq!(service.candidates[0].status, CandidateStatus::ServiceNotice);
    assert_eq!(
        service.candidates[0].url.as_ref().map(|v| v.value.as_str()),
        Some("https://mp.weixin.qq.com/mp/wappay?order=99&unknown_ref=xyz")
    );

    let mp = parse(
        br#"<msg><appmsg><type>33</type><title>Mini Program</title>
      <weappinfo><username>gh_app@app</username></weappinfo></appmsg></msg>"#,
    )?;
    assert_eq!(mp.shape, PushShape::NonArticleAppmsg);
    assert_eq!(mp.counts.article_candidates, 0);
    assert_eq!(mp.counts.non_article_entries, 1);
    assert_eq!(mp.candidates[0].status, CandidateStatus::NonArticle);
    Ok(())
}

#[test]
fn repeated_nested_positions_are_preserved_in_order() -> Result<()> {
    let xml = br#"<msg><appmsg><type>5</type>
      <url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=800&amp;idx=1&amp;sn=dup1</url>
      <mmreader><category type="20" count="3">
        <item><title>Pos 0</title><url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=800&amp;idx=1&amp;sn=dup1</url></item>
        <item><title>Pos 1</title><url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=800&amp;idx=2&amp;sn=mid2</url></item>
        <item><title>Pos 2</title><url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=800&amp;idx=1&amp;sn=dup1&amp;scene=38</url></item>
      </category></mmreader></appmsg></msg>"#;
    let push = parse(xml)?;
    assert_eq!(push.head.outcome, HeadOutcome::DuplicateHead);
    assert_eq!(push.counts.article_candidates, 3);
    assert_eq!(push.counts.repeated_positions, 1);
    assert_eq!(push.candidates[0].repeats_position_at, None);
    assert_eq!(
        push.candidates[2].repeats_position_at.as_deref(),
        Some("msg/appmsg/mmreader/category[0]/item[0]")
    );
    Ok(())
}

#[test]
fn credential_redaction_preserves_unknown_params_and_supports_strict_mode() -> Result<()> {
    let xml = br#"<msg>
      <tousername>wxid_owner_private_999</tousername>
      <fromusername>wxid_sender_private_888</fromusername>
      <appmsg>
        <type>5</type>
        <title>Public Article Title</title>
        <des>Public summary</des>
        <author>Author Name</author>
        <sourcedisplayname>Public Publisher</sourcedisplayname>
        <sourceusername>gh_public_01</sourceusername>
        <url><![CDATA[https://alice:topsecret@mp.weixin.qq.com/s?__biz=MzA1&mid=900&idx=1&sn=s900&pass_ticket=PT_SECRET&uin=UIN_SECRET&key=KEY_SECRET&exportkey=EK_SECRET&access_token=AT_SECRET&custom_keep=v%201&mystery_flag#wechat_redirect]]></url>
        <thumburl>https://bob:pw@mmbiz.qpic.cn/img/1?wx_fmt=png&amp;pass_ticket=IMG_SECRET&amp;extra_tag=ok</thumburl>
      </appmsg>
    </msg>"#;
    let push = parse(xml)?;
    let json = serde_json::to_string(&push)?;
    for forbidden in [
        "alice",
        "topsecret",
        "bob",
        "PT_SECRET",
        "UIN_SECRET",
        "KEY_SECRET",
        "EK_SECRET",
        "AT_SECRET",
        "IMG_SECRET",
        "wxid_owner_private_999",
        "wxid_sender_private_888",
    ] {
        assert!(!json.contains(forbidden), "leaked secret '{forbidden}'");
    }
    assert_eq!(
        push.candidates[0].url.as_ref().map(|v| v.value.as_str()),
        Some("https://mp.weixin.qq.com/s?__biz=MzA1&mid=900&idx=1&sn=s900&custom_keep=v%201&mystery_flag#wechat_redirect")
    );
    assert_eq!(
        push.candidates[0].cover.as_ref().map(|v| v.value.as_str()),
        Some("https://mmbiz.qpic.cn/img/1?wx_fmt=png&extra_tag=ok")
    );
    assert!(push
        .redactions
        .iter()
        .any(|r| r.kind == RedactionKind::UrlUserinfo));
    assert!(push
        .redactions
        .iter()
        .any(|r| r.kind == RedactionKind::UrlCredentialParam
            && r.field.as_deref() == Some("pass_ticket")));
    assert!(push
        .redactions
        .iter()
        .any(|r| r.kind == RedactionKind::RecipientIdentifier));
    assert!(push
        .redactions
        .iter()
        .any(|r| r.kind == RedactionKind::PersonalSenderIdentifier));

    let strict = push.redacted(RedactionMode::Strict);
    let strict_json = serde_json::to_string(&strict)?;
    for hidden in [
        "Public Article Title",
        "Public summary",
        "Author Name",
        "Public Publisher",
        "gh_public_01",
        "custom_keep",
        "s900",
    ] {
        assert!(
            !strict_json.contains(hidden),
            "strict mode leaked '{hidden}'"
        );
    }
    assert!(strict.candidates[0]
        .url
        .as_ref()
        .unwrap()
        .value
        .starts_with("https://mp.weixin.qq.com/[redacted:sha256:"));
    assert_eq!(strict.counts, push.counts);
    Ok(())
}

#[test]
fn bounded_output_on_repeated_links_duplicate_urls_and_deep_ignored_trees() -> Result<()> {
    // 200 identical nested items + 40 duplicate <url> tags on item 0 + deep ignored subtree.
    let mut xml = String::from("<msg><appmsg><type>5</type><extinfo>");
    for _ in 0..30 {
        xml.push_str("<ignored_sub>");
    }
    xml.push_str("payload");
    for _ in 0..30 {
        xml.push_str("</ignored_sub>");
    }
    xml.push_str("</extinfo><mmreader><category count=\"200\"><item><title>First</title>");
    for _ in 0..40 {
        xml.push_str("<url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=99&amp;idx=1&amp;sn=same&amp;pass_ticket=S</url>");
    }
    xml.push_str("</item>");
    for _ in 1..200 {
        xml.push_str("<item><url>https://mp.weixin.qq.com/s?__biz=MzA1&amp;mid=99&amp;idx=1&amp;sn=same</url></item>");
    }
    xml.push_str("</category></mmreader></appmsg></msg>");

    let push = parse(xml.as_bytes())?;
    assert_eq!(push.counts.article_candidates, 200);
    assert_eq!(push.counts.repeated_positions, 199);
    assert!(push.candidates[0].alternate_urls.len() <= 8);
    assert!(push.gaps.len() <= 128);
    assert!(push.redactions.len() <= 128);
    assert!(push.unknown_nodes.is_empty());
    Ok(())
}

#[test]
fn rejects_xxe_dtd_oversized_deep_malformed_and_compressed_inputs() {
    assert!(parse(br#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><msg>&xxe;</msg>"#).is_err());
    assert!(parse(
        br#"<!DOCTYPE lolz [<!ENTITY lol "lol"><!ENTITY lol2 "&lol;&lol;">]><msg>&lol2;</msg>"#
    )
    .is_err());
    assert!(parse(br#"<msg><appmsg><title>&custom_ent;</title></appmsg></msg>"#).is_err());
    assert!(
        parse(br#"<?xml-stylesheet type="text/xsl" href="http://127.0.0.1/x.xsl"?><msg/>"#)
            .is_err()
    );
    assert!(parse(br#"<?xml version="1.0" encoding="GBK"?><msg/>"#).is_err());

    let mut big = Vec::with_capacity(MAX_INPUT_BYTES + 16);
    big.extend_from_slice(b"<msg>");
    big.resize(MAX_INPUT_BYTES + 1, b'a');
    assert!(parse(&big).is_err());

    let deep = format!(
        "{}{}",
        "<a>".repeat(MAX_DEPTH + 1),
        "</a>".repeat(MAX_DEPTH + 1)
    );
    assert!(parse(deep.as_bytes()).is_err());

    let many = format!(
        "<mmreader><category>{}</category></mmreader>",
        "<item/>".repeat(MAX_ITEMS + 1)
    );
    assert!(parse(many.as_bytes()).is_err());

    for bad in [
        &b""[..],
        b"   \n\t ",
        b"<msg>\0</msg>",
        &[0xff, 0xfe, 0x00],
        &[0x1f, 0x8b, 0x08, 0x00],
        &[0x28, 0xb5, 0x2f, 0xfd],
        b"<msg><appmsg></msg>",
        b"<msg><appmsg>",
        b"<msg/><extra/>",
    ] {
        assert!(parse(bad).is_err(), "expected error for {:?}", bad);
    }

    let bad_scheme = parse(br#"<msg><appmsg><type>5</type><title>Bad</title><url>javascript:alert(1)</url></appmsg></msg>"#).unwrap();
    assert!(bad_scheme.candidates[0].url.is_none());
    assert_eq!(bad_scheme.candidates[0].status, CandidateStatus::MissingUrl);
    assert!(bad_scheme
        .gaps
        .iter()
        .any(|g| g.kind == GapKind::UnsupportedUrlScheme));
}

#[test]
fn contradictory_coordinates_or_aliases_do_not_collapse_positions() -> Result<()> {
    let base = "https://mp.weixin.qq.com/s?__biz=A&amp;mid=7&amp;idx=1&amp;sn=a";
    for (head, item) in [
        (format!("{base}&amp;idx=1"), base.to_owned()),
        (format!("{base}&amp;X=1"), format!("{base}&amp;x=1")),
        (
            "https://mp.weixin.qq.com/s/A</url><url>https://mp.weixin.qq.com/s/B".into(),
            "https://mp.weixin.qq.com/s/A".into(),
        ),
    ] {
        let xml = format!("<appmsg><url>{head}</url><mmreader><category><item><url>{item}</url></item><item><url>https://mp.weixin.qq.com/s/B</url></item></category></mmreader></appmsg>");
        let result = parse(xml.as_bytes())?;
        assert_eq!(result.head.outcome, HeadOutcome::Unresolved);
        assert_eq!(result.counts.ambiguous_candidates, 1);
        assert_eq!(result.counts.article_candidates, 2);
    }
    Ok(())
}
