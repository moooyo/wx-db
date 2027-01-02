use std::collections::HashMap;

use super::*;

#[test]
fn parses_transfer_finder_miniprogram_location_and_sticker() {
    let mut caps = HashMap::new();
    caps.insert("aabb".repeat(8), "点赞".into());

    let tr = parse_rich_message(
        49,
        2000,
        "<msg><appmsg><wcpayinfo><paysubtype>1</paysubtype><feedesc>￥88.00</feedesc><pay_memo>午饭</pay_memo><transferid>T123</transferid><payer_username><![CDATA[wxid_a]]></payer_username><receiver_username><![CDATA[wxid_b]]></receiver_username></wcpayinfo></appmsg></msg>",
        &caps,
    );
    assert_eq!(tr.readable_text.as_deref(), Some("[发起转账 ￥88.00] 午饭"));
    assert_eq!(tr.transfer_id.as_deref(), Some("T123"));
    let details = extract_transfer_details(
        "wxid_a:\n<msg><appmsg><wcpayinfo><paysubtype>9</paysubtype><feedesc><![CDATA[¥1.00]]></feedesc><transferid>T9</transferid><payer_username><![CDATA[wxid_a]]></payer_username><receiver_username><![CDATA[wxid_b]]></receiver_username></wcpayinfo></appmsg></msg>",
    );
    assert_eq!(details.payer.as_deref(), Some("wxid_a"));
    assert_eq!(details.receiver.as_deref(), Some("wxid_b"));
    assert_eq!(
        transfer_status_code_from_subtype(details.pay_subtype.as_deref()),
        Some(4)
    );
    assert_eq!(transfer_status_code_from_subtype(Some("10")), Some(5));
    assert_eq!(transfer_status_code_from_subtype(Some("8")), Some(3));

    let mp = parse_rich_message(
        49,
        33,
        "<msg><appmsg><title>航班动态</title><sourcedisplayname>航旅纵横</sourcedisplayname></appmsg></msg>",
        &caps,
    );
    assert_eq!(
        mp.readable_text.as_deref(),
        Some("[小程序 · 航旅纵横] 航班动态")
    );

    let loc = parse_rich_message(
        48,
        0,
        r#"<msg><location poiname="人民广场" label="上海市黄浦区" /></msg>"#,
        &caps,
    );
    assert_eq!(
        loc.readable_text.as_deref(),
        Some("[位置] 人民广场 (上海市黄浦区)")
    );

    let st = parse_rich_message(
        47,
        0,
        &format!(
            r#"<msg><emoji md5="{}" cdnurl="https://example.com/e.gif" /></msg>"#,
            "aabb".repeat(8)
        ),
        &caps,
    );
    assert_eq!(st.readable_text.as_deref(), Some("[表情: 点赞]"));

    // Recall notice must strip <revoketime>0</revoketime>
    let rev = parse_rich_message(
        10000,
        0,
        r#"<sysmsg type="revokemsg"><revokemsg><content>"张三" 撤回了一条消息</content><revoketime>0</revoketime></revokemsg></sysmsg>"#,
        &caps,
    );
    assert_eq!(
        rev.readable_text.as_deref(),
        Some("\"张三\" 撤回了一条消息")
    );

    // WeCom contact card (type 66) and whitespace around `=` in attributes
    let wc = parse_rich_message(66, 0, r#"<msg nickname = "小孙" />"#, &caps);
    assert_eq!(wc.readable_text.as_deref(), Some("[企业微信名片] 小孙"));
    assert_eq!(
        extract_xml_attr(
            r#"<videomsg fromusername = "alice" md5 = "0123" />"#,
            "fromusername"
        )
        .as_deref(),
        Some("alice")
    );

    // Merged forward nested <recorditem><![CDATA[<recordinfo>...]]></recorditem>
    let fwd_xml = r#"<msg><appmsg><title>聊天记录</title><recorditem><![CDATA[<recordinfo><datalist><dataitem datatype="1"><sourcename>刘飞</sourcename><sourcetime>2026-11-30 15:03:24</sourcetime><datadesc>正文内容</datadesc></dataitem></datalist></recordinfo>]]></recorditem></appmsg></msg>"#;
    let (ftitle, fitems) = extract_forwarded_record(fwd_xml);
    assert_eq!(ftitle.as_deref(), Some("聊天记录"));
    assert_eq!(fitems.len(), 1);
    assert_eq!(fitems[0]["sender"], "刘飞");
    assert_eq!(fitems[0]["text"], "正文内容");

    // CDATA quote (49, 57) + reply preview
    let qxml = r#"<msg><appmsg><title><![CDATA[@Celia 回复正文]]></title><refermsg><type>1</type><svrid>987654</svrid><displayname>Celia</displayname><content>原消息</content></refermsg></appmsg></msg>"#;
    assert_eq!(
        extract_quote_fields(qxml),
        Some(("@Celia 回复正文".to_string(), Some(987654)))
    );
    assert_eq!(
        extract_reply_preview(qxml),
        Some(("Celia".to_string(), "原消息".to_string()))
    );

    // Group announcement (49, 87) and WeChat gift (49, 124)
    let ann = parse_rich_message(
        49,
        87,
        r#"<msg><appmsg><type>87</type><announcement><![CDATA[<group_notice_item><datalist><dataitem datatype="1"><datadesc>活动通知</datadesc></dataitem></datalist></group_notice_item>]]></announcement></appmsg></msg>"#,
        &caps,
    );
    assert_eq!(ann.readable_text.as_deref(), Some("[群公告] 活动通知"));

    let gift = parse_rich_message(
        49,
        124,
        r#"<msg><appmsg><title>微信礼物</title><type>124</type><ecsgift><wishmessage><![CDATA[一起来抽奖]]></wishmessage></ecsgift></appmsg></msg>"#,
        &caps,
    );
    assert_eq!(gift.readable_text.as_deref(), Some("[微信礼物] 一起来抽奖"));
}

#[test]
fn parses_forwarded_links_media_ids_and_nested_records() {
    // 1. Links + image dataid + direct <recordxml> 2-level nested forward
    let xml = r#"<msg><appmsg><title>群聊的聊天记录</title><recorditem><![CDATA[
        <recordinfo><datalist>
            <dataitem datatype="5" dataid="id_link1">
                <sourcename>江城子</sourcename>
                <sourcetime>2026-12-10 07:17:00</sourcetime>
                <datatitle>快捷支付单笔满一千享2倍积分</datatitle>
                <datadesc>活动期间报名即享双倍积分</datadesc>
                <weburlitem><link>https://example.com/promo-2x</link></weburlitem>
            </dataitem>
            <dataitem datatype="2" dataid="id_img1">
                <sourcename>林知夏</sourcename>
                <sourcetime>2026-12-10 07:18:00</sourcetime>
            </dataitem>
            <dataitem datatype="17" dataid="id_nested1">
                <sourcename>陈一舟</sourcename>
                <sourcetime>2026-12-10 07:19:00</sourcetime>
                <datatitle>早期讨论记录</datatitle>
                <datadesc>王可: 先按方案B推进</datadesc>
                <recordxml><recordinfo><title>早期讨论记录</title><datalist>
                    <dataitem datatype="1" dataid="id_inner1">
                        <sourcename>王可</sourcename>
                        <sourcetime>2026-12-09 20:10:00</sourcetime>
                        <datadesc>先按方案B推进</datadesc>
                    </dataitem>
                    <dataitem datatype="17" dataid="id_nested2">
                        <sourcename>周屿</sourcename>
                        <sourcetime>2026-12-09 20:11:00</sourcetime>
                        <datatitle>第三层备忘</datatitle>
                        <recordxml><recordinfo><datalist>
                            <dataitem datatype="1" dataid="id_deep">
                                <sourcename>周屿</sourcename>
                                <sourcetime>2026-12-08 18:00:00</sourcetime>
                                <datadesc>最深层关键词_NESTED_OK</datadesc>
                            </dataitem>
                        </datalist></recordinfo></recordxml>
                    </dataitem>
                </datalist></recordinfo></recordxml>
            </dataitem>
        </datalist></recordinfo>
    ]]></recorditem></appmsg></msg>"#;

    let (title, items) = extract_forwarded_record(xml);
    assert_eq!(title.as_deref(), Some("群聊的聊天记录"));
    assert_eq!(items.len(), 3);

    assert_eq!(items[0]["datatype"], "5");
    assert_eq!(items[0]["sender"], "江城子");
    assert_eq!(items[0]["text"], "快捷支付单笔满一千享2倍积分");
    assert_eq!(items[0]["desc"], "活动期间报名即享双倍积分");
    assert_eq!(items[0]["url"], "https://example.com/promo-2x");

    assert_eq!(items[1]["datatype"], "2");
    assert_eq!(items[1]["dataid"], "id_img1");
    assert_eq!(items[1]["text"], "[图片]");

    assert_eq!(items[2]["datatype"], "17");
    assert_eq!(items[2]["title"], "早期讨论记录");
    let lvl2 = items[2]["items"].as_array().unwrap();
    assert_eq!(lvl2.len(), 2);
    assert_eq!(lvl2[0]["text"], "先按方案B推进");
    let lvl3 = lvl2[1]["items"].as_array().unwrap();
    assert_eq!(lvl3.len(), 1);
    assert_eq!(lvl3[0]["text"], "最深层关键词_NESTED_OK");

    // 2. CDATA-escaped <recorditem> inside <dataitem datatype="17">
    let cdata_nested = r#"<msg><appmsg><title>外层记录</title><recorditem><![CDATA[<recordinfo><datalist><dataitem datatype="17"><sourcename>Alice</sourcename><datatitle>内层记录</datatitle><recorditem>&lt;recordinfo&gt;&lt;datalist&gt;&lt;dataitem datatype="1"&gt;&lt;sourcename&gt;Bob&lt;/sourcename&gt;&lt;datadesc&gt;转义嵌套正文&lt;/datadesc&gt;&lt;/dataitem&gt;&lt;/datalist&gt;&lt;/recordinfo&gt;</recorditem></dataitem></datalist></recordinfo>]]></recorditem></appmsg></msg>"#;
    let (_, citems) = extract_forwarded_record(cdata_nested);
    assert_eq!(citems.len(), 1);
    assert_eq!(citems[0]["items"][0]["sender"], "Bob");
    assert_eq!(citems[0]["items"][0]["text"], "转义嵌套正文");
}

#[test]
fn parses_all_structured_sysmsg_variants_and_group_renames() {
    let caps = HashMap::new();

    // 1. sysmsgtemplate group rename (Chinese)
    let rename_zh = r#"<sysmsg type="sysmsgtemplate">
        <sysmsgtemplate>
            <content_template type="tmpl_type_profile">
                <plain><![CDATA[]]></plain>
                <template><![CDATA["$username$"修改群名为“$remark$”]]></template>
                <link_list>
                    <link name="username" type="link_profile">
                        <memberlist>
                            <member>
                                <username><![CDATA[wxid_alice01]]></username>
                                <nickname><![CDATA[Alice]]></nickname>
                            </member>
                        </memberlist>
                    </link>
                    <link name="remark" type="link_plain">
                        <plain><![CDATA[已结算]]></plain>
                    </link>
                </link_list>
            </content_template>
        </sysmsgtemplate>
    </sysmsg>"#;
    assert_eq!(
        parse_rich_message(10002, 0, rename_zh, &caps).readable_text.as_deref(),
        Some("\"Alice\"修改群名为“已结算”")
    );
    assert_eq!(extract_group_rename_name(rename_zh).as_deref(), Some("已结算"));

    // 2. sysmsgtemplate group rename (English)
    let rename_en = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA["$username$" changed the group name to "$remark$"]]></template><link_list><link name="username" type="link_profile"><memberlist><member><username><![CDATA[wxid_bob]]></username><nickname><![CDATA[Bob]]></nickname></member></memberlist></link><link name="remark" type="link_plain"><plain><![CDATA[Project Alpha]]></plain></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
    assert_eq!(
        parse_rich_message(10002, 0, rename_en, &caps).readable_text.as_deref(),
        Some("\"Bob\" changed the group name to \"Project Alpha\"")
    );
    assert_eq!(
        extract_group_rename_name(rename_en).as_deref(),
        Some("Project Alpha")
    );

    // 3. sysmsgtemplate invite with multiple members and separator preserving trailing space
    let invite = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA[$username$ invited $names$ to the group chat]]></template><link_list><link name="username" type="link_profile"><memberlist><member><username><![CDATA[u1]]></username><nickname><![CDATA[Alice]]></nickname></member></memberlist></link><link name="names" type="link_profile"><memberlist><member><username><![CDATA[u2]]></username><nickname><![CDATA[Bob]]></nickname></member><member><username><![CDATA[u3]]></username><nickname><![CDATA[Carol]]></nickname></member></memberlist><separator><![CDATA[, ]]></separator></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
    assert_eq!(
        parse_rich_message(10002, 0, invite, &caps).readable_text.as_deref(),
        Some("Alice invited Bob, Carol to the group chat")
    );
    assert_eq!(extract_group_rename_name(invite), None);

    // 4. sysmsgtemplate with hidden="1" revoke link suppressed cleanly
    let with_revoke = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profilewithrevoke"><plain><![CDATA[]]></plain><template><![CDATA[你邀请"$names$"加入了群聊  $revoke$]]></template><link_list><link name="names" type="link_profile"><memberlist><member><username><![CDATA[wxid_u1]]></username><nickname><![CDATA[小明]]></nickname></member></memberlist><separator><![CDATA[、]]></separator></link><link name="revoke" type="link_revoke" hidden="1"><title><![CDATA[撤销]]></title><usernamelist><username><![CDATA[wxid_u1]]></username></usernamelist></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
    assert_eq!(
        parse_rich_message(10002, 0, with_revoke, &caps).readable_text.as_deref(),
        Some("你邀请\"小明\"加入了群聊")
    );

    // 5. sysmsgtemplate with populated <plain> fallback (e.g. gift draw / ecs jump info)
    let gift_draw = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_ecs_receive_gift"><plain><![CDATA[你参与了好友发起的礼物抽奖，但未抽中]]></plain><pc_plain><![CDATA[你参与了好友发起的礼物抽奖，但未抽中]]></pc_plain><template><![CDATA[你参与了好友发起的$gift$抽奖，但未抽中]]></template><link_list><link name="gift" type="link_ecs_gift"><ecsgift><orderid><![CDATA[4225703860581964800]]></orderid></ecsgift></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
    assert_eq!(
        parse_rich_message(10002, 0, gift_draw, &caps).readable_text.as_deref(),
        Some("你参与了好友发起的礼物抽奖，但未抽中")
    );

    // 6. sysmsgtemplate with nested <window_template><title> must use direct child <title>
    let succeed = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="new_tmpl_type_succeed_contact"><plain><![CDATA[]]></plain><template><![CDATA[$heirname$ will take over from $originname$.\n$switch$]]></template><link_list><link name="heirname" type="link_plain"><plain><![CDATA[Agent B]]></plain></link><link name="originname" type="link_plain"><plain><![CDATA[Agent A]]></plain></link><link name="switch" type="new_link_succeed_contact"><title><![CDATA[Don't Add Now]]></title><window_template type="new_tmpl_type_succeed_contact_window"><title><![CDATA[Modal warning title]]></title></window_template></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
    assert_eq!(
        parse_rich_message(10002, 0, succeed, &caps).readable_text.as_deref(),
        Some("Agent B will take over from Agent A. Don't Add Now")
    );

    // 7. revokemsgcontent (unescaping &quot; and dropping isRead/scene/reEdit metadata)
    let rmc = r#"<sysmsg type="revokemsgcontent"><revokemsgcontent><link><isRead>1</isRead><scene>revokemsgcontent</scene><reEditStringContent>secret text</reEditStringContent><stringContent>&quot;Alice&quot; 撤回了一条消息</stringContent><reEditServerTime>1791953385</reEditServerTime><canReEdit>1</canReEdit></link><text>&quot;Alice&quot; 撤回了一条消息</text></revokemsgcontent></sysmsg>"#;
    assert_eq!(
        parse_rich_message(10002, 0, rmc, &caps).readable_text.as_deref(),
        Some("\"Alice\" 撤回了一条消息")
    );

    // 8. editrevokecontent (direct child <text> only, ignoring <link><text> and metadata)
    let erc = r#"<sysmsg type="editrevokecontent"><editrevokecontent><text><![CDATA[你撤回了一条消息]]></text><link><scene>editrevokecontent</scene><text><![CDATA[重新编辑]]></text><revokecontent><![CDATA[original body]]></revokecontent><referid><![CDATA[0]]></referid><createTime><![CDATA[1760451332]]></createTime></link></editrevokecontent></sysmsg>"#;
    assert_eq!(
        parse_rich_message(10002, 0, erc, &caps).readable_text.as_deref(),
        Some("你撤回了一条消息")
    );

    // 9. mmchatroomtopmsg pin (op=1) and unpin (op=2)
    let pin = r#"<sysmsg type="mmchatroomtopmsg"><mmchatroomtopmsg><chatroomname><![CDATA[100@chatroom]]></chatroomname><op><![CDATA[1]]></op><newmsgid><![CDATA[12345]]></newmsgid><username><![CDATA[wxid_u1]]></username><nickname><![CDATA[Alice]]></nickname></mmchatroomtopmsg><chatroominfoversion><![CDATA[10]]></chatroominfoversion></sysmsg>"#;
    assert_eq!(
        parse_rich_message(10000, 0, pin, &caps).readable_text.as_deref(),
        Some("\"Alice\" 置顶了一条消息")
    );
    let unpin = pin.replace("<op><![CDATA[1]]></op>", "<op><![CDATA[2]]></op>");
    assert_eq!(
        parse_rich_message(10000, 0, &unpin, &caps).readable_text.as_deref(),
        Some("\"Alice\" 移除了置顶消息")
    );

    // 10. Inline $wxid_...$ placeholder resolution
    let resolved = resolve_inline_wxid_placeholders(
        "你领取了$wxid_alice01$和$wxid_unknown$的红包",
        |h| (h == "wxid_alice01").then(|| "Alice".to_string()),
    );
    assert_eq!(resolved, "你领取了Alice和$wxid_unknown$的红包");
}

#[test]
fn parses_solitaire_prefixed_refermsg_html_links_and_edge_rich_xml() {
    let caps = HashMap::new();

    // 1. Solitaire XML
    let sol = r#"<solitaire><tt>0-10</tt><content><s>2</s><i><u>wxid_a</u><s>.</s><c>Alice</c></i><i><u>wxid_b</u><s>.</s><c></c></i></content></solitaire>"#;
    let parsed_sol = parse_solitaire_content(sol, |u| (u == "wxid_b").then(|| "Bob".into()));
    assert_eq!(parsed_sol, "1. Alice\n2. Bob");

    // 2. Group chat refermsg with `wxid_:\n<?xml ...><msg><img ...`
    let ref_img = r#"<msg><appmsg><title>haha</title><type>57</type><refermsg><type>3</type><displayname>Alice</displayname><content>wxid_alice:
&lt;?xml version="1.0"?&gt;
&lt;msg&gt;&lt;img aeskey="abc" /&gt;&lt;/msg&gt;</content></refermsg></appmsg></msg>"#;
    assert_eq!(
        extract_reply_preview(ref_img),
        Some(("Alice".to_string(), "[图片]".to_string()))
    );

    // 3. Link card with HTML <a> tags stripped and empty title fallback to URL / label
    let link_html = r#"<msg><appmsg><title>新闻</title><des><![CDATA[推荐：<a href="https://example.com">点击查看</a>]]></des><type>5</type></appmsg></msg>"#;
    assert_eq!(
        parse_rich_message(49, 5, link_html, &caps)
            .readable_text
            .as_deref(),
        Some("[链接] 新闻 — 推荐：点击查看")
    );
    let link_empty = r#"<msg><appmsg><title /><type>5</type><url>https://example.com/a</url></appmsg></msg>"#;
    assert_eq!(
        parse_rich_message(49, 5, link_empty, &caps)
            .readable_text
            .as_deref(),
        Some("[链接] https://example.com/a")
    );
    let note_empty = r#"<msg><appmsg><title /><des /><type>24</type><url>https://support.weixin.qq.com/update/</url></appmsg></msg>"#;
    assert_eq!(
        parse_rich_message(49, 24, note_empty, &caps)
            .readable_text
            .as_deref(),
        Some("[笔记]")
    );

    // 4. Empty-title merged forward, whitespace-title quote, (67, 0) WeCom kefu card, (62, 0) sight video
    let fwd_empty = r#"<?xml version="1.0"?><msg><appmsg><title /><type>19</type></appmsg></msg>"#;
    assert_eq!(extract_forwarded_record(fwd_empty).0.as_deref(), Some("[聊天记录]"));
    let quote_ws = "<msg><appmsg><title>\u{00a0} </title><type>57</type><refermsg><svrid>42</svrid></refermsg></appmsg></msg>";
    assert_eq!(extract_quote_fields(quote_ws), Some((String::new(), Some(42))));
    let kefu = r#"<msg nickname="售前客服" openimdesc="示例公司" />"#;
    assert_eq!(
        parse_rich_message(67, 0, kefu, &caps).readable_text.as_deref(),
        Some("[企业微信名片] 售前客服 · 示例公司")
    );
    assert_eq!(
        parse_rich_message(62, 0, "<msg><videomsg /></msg>", &caps)
            .readable_text
            .as_deref(),
        Some("[视频]")
    );

    // 5. Group split (群收款) detection
    let split_xml = r#"<msg><appmsg><type>2001</type><thumburl><![CDATA[https://wx.gtimg.com/hongbao/img/newaa_3x.png]]></thumburl><wcpayinfo><sendertitle>活动收款</sendertitle></wcpayinfo></appmsg></msg>"#;
    assert!(is_group_split_xml(split_xml));
    assert_eq!(
        parse_rich_message(49, 2001, split_xml, &caps)
            .readable_text
            .as_deref(),
        Some("[群收款] 活动收款")
    );
}

#[test]
fn extract_link_card_meta_handles_video_cdata_lowurl_and_filters_stubs() {
    // Video link card (sub_type=4) with XML-escaped query params and <appinfo><appname>
    let video_xml = r#"<?xml version="1.0"?>
    <msg>
        <appmsg>
            <title>Example Hotel Review</title>
            <type>4</type>
            <url>https://www.example.com/item/123?a=1&amp;b=2</url>
            <lowurl>https://m.example.com/item/123</lowurl>
        </appmsg>
        <appinfo><version>1</version><appname>ExampleApp</appname></appinfo>
    </msg>"#;
    assert_eq!(
        extract_link_card_meta(video_xml),
        LinkCardMeta {
            url: Some("https://www.example.com/item/123?a=1&b=2".into()),
            source: Some("ExampleApp".into()),
        }
    );

    // CDATA URL and CDATA appname
    let cdata_xml = r#"<msg><appmsg><type>5</type><url><![CDATA[https://news.example.org/post?x=1&y=2]]></url><sourcedisplayname><![CDATA[News]]></sourcedisplayname></appmsg><appinfo><appname><![CDATA[Reader]]></appname></appinfo></msg>"#;
    assert_eq!(
        extract_link_card_meta(cdata_xml),
        LinkCardMeta {
            url: Some("https://news.example.org/post?x=1&y=2".into()),
            source: Some("Reader".into()),
        }
    );

    // Upgrade stub in <url> falls back to valid <lowurl>
    let fallback_xml = r#"<msg><appmsg><type>92</type><url>https://support.weixin.qq.com/update/?type=1</url><lowurl>https://music.example.com/track/7</lowurl><sourcedisplayname>MusicBox</sourcedisplayname></appmsg></msg>"#;
    assert_eq!(
        extract_link_card_meta(fallback_xml),
        LinkCardMeta {
            url: Some("https://music.example.com/track/7".into()),
            source: Some("MusicBox".into()),
        }
    );

    // Mini-program relative path, javascript scheme, and WeChat upgrade/waerrpage/notsupport stubs are rejected
    for bad in [
        "pages/wxLogin/authIndex?foo=1",
        "javascript:alert(1)",
        "https://support.weixin.qq.com/update/",
        "https://support.weixin.qq.com/cgi-bin/mmsupport-bin/readtemplate?t=page/common_page__upgrade",
        "https://mp.weixin.qq.com/mp/waerrpage?appid=wx123&type=upgrade#wechat_redirect",
        "https://support.weixin.qq.com/cgi-bin/mmsupportacctnodeweb-bin/pages/notsupport",
    ] {
        let xml = format!("<msg><appmsg><type>5</type><url><![CDATA[{bad}]]></url></appmsg></msg>");
        assert_eq!(extract_link_card_meta(&xml).url, None, "should reject {bad}");
    }

    // Malformed closing tag in sub_type=44 still extracts sourcedisplayname and rejects waerrpage
    let malformed_xml = r#"<msg><appmsg><type>44</type><url>https://mp.weixin.qq.com/mp/waerrpage?type=upgrade</url><sourcedisplayname>Reviews</sourcedisplayname></appmsg><appinfo><appname><![CDATA[]]></appnamemultilanguagekey></appinfo></msg>"#;
    assert_eq!(
        extract_link_card_meta(malformed_xml),
        LinkCardMeta {
            url: None,
            source: Some("Reviews".into()),
        }
    );
}

#[test]
fn extract_rich_payload_covers_all_variants_from_raw_xml() {
    // 1. Transfer (with group-chat prefix and fullwidth currency normalized to ¥)
    let tr_xml = "wxid_a:\n<msg><appmsg><wcpayinfo><paysubtype>1</paysubtype><feedesc><![CDATA[￥88.50]]></feedesc><pay_memo>午饭</pay_memo><transferid>T_001</transferid><payer_username>wxid_a</payer_username><receiver_username>wxid_b</receiver_username></wcpayinfo></appmsg></msg>";
    assert_eq!(
        extract_rich_payload(49, 2000, tr_xml, "[发起转账 ￥88.50] 午饭"),
        Some(RichPayload::Transfer {
            amount: Some("¥88.50".into()),
            memo: Some("午饭".into()),
            pay_subtype: Some("1".into()),
            transfer_id: Some("T_001".into()),
            payer: Some("wxid_a".into()),
            receiver: Some("wxid_b".into()),
        })
    );

    // 2. RedPacket (regular + group split)
    let rp_xml = r#"<msg><appmsg><type>2001</type><wcpayinfo><sendertitle>恭喜发财</sendertitle></wcpayinfo></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 2001, rp_xml, "[微信红包] 恭喜发财"),
        Some(RichPayload::RedPacket {
            wish: Some("恭喜发财".into()),
            is_group_split: false,
        })
    );
    let split_xml = r#"<msg><appmsg><type>2001</type><thumburl><![CDATA[https://wx.gtimg.com/hongbao/img/newaa_3x.png]]></thumburl><wcpayinfo><sendertitle>周末聚餐AA</sendertitle></wcpayinfo></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 2001, split_xml, "[群收款] 周末聚餐AA"),
        Some(RichPayload::RedPacket {
            wish: Some("周末聚餐AA".into()),
            is_group_split: true,
        })
    );
    assert_eq!(
        extract_rich_payload(49, 2003, rp_xml, "[微信红包] 恭喜发财"),
        Some(RichPayload::RedPacket {
            wish: Some("恭喜发财".into()),
            is_group_split: false,
        })
    );

    // 3. Location (48 with parenthesized POI + coordinates, and 49/17 live location share)
    let loc_xml = r#"<msg><location x="39.9087" y="116.4605" scale="16" label="北京市朝阳区建国门外大街1号" poiname="星巴克(国贸店)" /></msg>"#;
    assert_eq!(
        extract_rich_payload(
            48,
            0,
            loc_xml,
            "[位置] 星巴克(国贸店) (北京市朝阳区建国门外大街1号)"
        ),
        Some(RichPayload::Location {
            poi: Some("星巴克(国贸店)".into()),
            label: Some("北京市朝阳区建国门外大街1号".into()),
            lat: Some("39.9087".into()),
            lng: Some("116.4605".into()),
        })
    );
    let live_loc_xml =
        r#"<msg><appmsg><title>我发起了位置共享</title><type>17</type></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 17, live_loc_xml, "[位置共享] 我发起了位置共享"),
        Some(RichPayload::Location {
            poi: Some("我发起了位置共享".into()),
            label: None,
            lat: None,
            lng: None,
        })
    );

    // 4. ContactCard (personal 42 + WeCom 66/67)
    let card_xml = r#"<msg username="wxid_alice" nickname="Alice" alias="alice_2026" />"#;
    assert_eq!(
        extract_rich_payload(42, 0, card_xml, "[名片] Alice"),
        Some(RichPayload::ContactCard {
            nickname: "Alice".into(),
            alias: Some("alice_2026".into()),
            username: Some("wxid_alice".into()),
        })
    );
    let wecom_xml = r#"<msg username="10086@openim" nickname="小孙" openimdesc="示例公司" />"#;
    assert_eq!(
        extract_rich_payload(66, 0, wecom_xml, "[企业微信名片] 小孙 · 示例公司"),
        Some(RichPayload::ContactCard {
            nickname: "小孙".into(),
            alias: Some("示例公司".into()),
            username: Some("10086@openim".into()),
        })
    );

    // 5. VoipCall (video room_type=0, voice room_type=1, legacy invitetype+duration, literal token)
    let voip_video = r#"<voipmsg type="VoIPBubbleMsg"><VoIPBubbleMsg><msg><![CDATA[通话时长 01:05]]></msg><room_type>0</room_type></VoIPBubbleMsg></voipmsg>"#;
    assert_eq!(
        extract_rich_payload(50, 0, voip_video, "[语音/视频通话]"),
        Some(RichPayload::VoipCall {
            media_type: "video".into(),
            text: "通话时长 01:05".into(),
        })
    );
    let voip_voice = r#"<voipmsg type="VoIPBubbleMsg"><VoIPBubbleMsg><msg><![CDATA[已取消]]></msg><room_type>1</room_type></VoIPBubbleMsg></voipmsg>"#;
    assert_eq!(
        extract_rich_payload(50, 0, voip_voice, "[语音/视频通话]"),
        Some(RichPayload::VoipCall {
            media_type: "voice".into(),
            text: "已取消".into(),
        })
    );
    let voip_legacy = r#"<voipinvitemsg><invitetype>0</invitetype></voipinvitemsg><voiplocalinfo><duration>125</duration></voiplocalinfo>"#;
    assert_eq!(
        extract_rich_payload(50, 0, voip_legacy, "[语音/视频通话]"),
        Some(RichPayload::VoipCall {
            media_type: "video".into(),
            text: "通话时长 02:05".into(),
        })
    );
    assert_eq!(
        extract_rich_payload(50, 0, "voip_content_video", "[语音/视频通话]"),
        Some(RichPayload::VoipCall {
            media_type: "video".into(),
            text: "视频通话".into(),
        })
    );

    // 6. Channels (video 51 + live 63)
    let ch_xml = r#"<msg><appmsg><type>51</type><finderFeed><nickname>科普君</nickname><desc>量子计算入门</desc></finderFeed></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 51, ch_xml, "[视频号] 科普君: 量子计算入门"),
        Some(RichPayload::Channels {
            author: Some("科普君".into()),
            title: Some("量子计算入门".into()),
            is_live: false,
        })
    );
    let ch_live_xml = r#"<msg><appmsg><type>63</type><finderLive><nickname>主播A</nickname><desc>晚间答疑</desc></finderLive></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 63, ch_live_xml, "[视频号直播] 主播A: 晚间答疑"),
        Some(RichPayload::Channels {
            author: Some("主播A".into()),
            title: Some("晚间答疑".into()),
            is_live: true,
        })
    );

    // 7. MiniProgram (33 & 36)
    let mp_xml = r#"<msg><appmsg><title>航班动态</title><sourcedisplayname>航旅纵横</sourcedisplayname></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 33, mp_xml, "[小程序 · 航旅纵横] 航班动态"),
        Some(RichPayload::MiniProgram {
            app_name: Some("航旅纵横".into()),
            title: Some("航班动态".into()),
        })
    );
    assert_eq!(
        extract_rich_payload(49, 36, mp_xml, "[小程序 · 航旅纵横] 航班动态"),
        Some(RichPayload::MiniProgram {
            app_name: Some("航旅纵横".into()),
            title: Some("航班动态".into()),
        })
    );

    // 8. Music (49, 3) with hyphenated title and <dataurl> fallback
    let music_xml = r#"<msg><appmsg><title>A-B</title><des>Artist</des><type>3</type><url>https://music.example.com/1</url></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 3, music_xml, "[音乐] A-B — Artist"),
        Some(RichPayload::Music {
            title: "A-B".into(),
            artist: Some("Artist".into()),
            url: Some("https://music.example.com/1".into()),
        })
    );
    let music_dataurl_xml = r#"<msg><appmsg><title>Anti-Hero</title><type>3</type><dataurl>https://cdn.example.com/song.mp3</dataurl></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 3, music_dataurl_xml, "[音乐] Anti-Hero"),
        Some(RichPayload::Music {
            title: "Anti-Hero".into(),
            artist: None,
            url: Some("https://cdn.example.com/song.mp3".into()),
        })
    );

    // 9. Announcement (49, 87)
    let ann_xml = r#"<msg><appmsg><type>87</type><announcement><![CDATA[<group_notice_item><datalist><dataitem datatype="1"><datadesc>明天上午十点开会</datadesc></dataitem></datalist></group_notice_item>]]></announcement></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 87, ann_xml, "[群公告] 明天上午十点开会"),
        Some(RichPayload::Announcement {
            text: "明天上午十点开会".into(),
        })
    );

    // 10. Gift (49, 124)
    let gift_xml = r#"<msg><appmsg><title>微信礼物</title><type>124</type><ecsgift><wishmessage><![CDATA[生日快乐]]></wishmessage></ecsgift></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 124, gift_xml, "[微信礼物] 生日快乐"),
        Some(RichPayload::Gift {
            title: "生日快乐".into(),
        })
    );

    // 11. LinkCard (regular + service notice via gh_3dfda90e39d6 / template_detail)
    let link_xml = r#"<msg><appmsg><title>Rust 1.90 发布</title><des>更快的编译器与新特性</des><type>5</type><url>https://blog.rust-lang.org/post</url><sourcedisplayname>Rust Blog</sourcedisplayname></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 5, link_xml, "[链接] Rust 1.90 发布 — 更快的编译器与新特性"),
        Some(RichPayload::LinkCard {
            title: "Rust 1.90 发布".into(),
            desc: Some("更快的编译器与新特性".into()),
            url: Some("https://blog.rust-lang.org/post".into()),
            source: Some("Rust Blog".into()),
            is_service_notice: false,
        })
    );
    let pay_notice_xml = r#"<msg><fromusername>gh_3dfda90e39d6</fromusername><appmsg><title>付款成功</title><des>金额 ¥12.00</des><type>5</type></appmsg></msg>"#;
    assert_eq!(
        extract_rich_payload(49, 5, pay_notice_xml, "[链接] 付款成功 — 金额 ¥12.00"),
        Some(RichPayload::LinkCard {
            title: "付款成功".into(),
            desc: Some("金额 ¥12.00".into()),
            url: None,
            source: None,
            is_service_notice: true,
        })
    );

    // 12. Sticker (47 and 49/8)
    let st_xml = r#"<msg><emoji md5="AABBCCDD0011223344556677889900FF" cdnurl="https://example.com/e.gif" /></msg>"#;
    assert_eq!(
        extract_rich_payload(47, 0, st_xml, "[表情: 点赞]"),
        Some(RichPayload::Sticker {
            md5: Some("aabbccdd0011223344556677889900ff".into()),
            caption: Some("点赞".into()),
        })
    );
    assert_eq!(
        extract_rich_payload(49, 8, st_xml, "[表情]"),
        Some(RichPayload::Sticker {
            md5: Some("aabbccdd0011223344556677889900ff".into()),
            caption: None,
        })
    );

    // 13. System (10000 and 10002, including resolved $wxid_...$ preference)
    let sys_xml = r#"<sysmsg type="revokemsg"><revokemsg><content>"张三" 撤回了一条消息</content><revoketime>0</revoketime></revokemsg></sysmsg>"#;
    assert_eq!(
        extract_rich_payload(10000, 0, sys_xml, "\"张三\" 撤回了一条消息"),
        Some(RichPayload::System {
            text: "\"张三\" 撤回了一条消息".into(),
        })
    );
    let wxid_sys_xml = "<_wc_custom_link_>你领取了$wxid_alice$的红包</_wc_custom_link_>";
    assert_eq!(
        extract_rich_payload(10002, 0, wxid_sys_xml, "你领取了Alice的红包"),
        Some(RichPayload::System {
            text: "你领取了Alice的红包".into(),
        })
    );

    // Non-rich types return None
    for (mt, st) in [
        (1, 0),
        (3, 0),
        (34, 0),
        (43, 0),
        (62, 0),
        (49, 1),
        (49, 6),
        (49, 19),
        (49, 57),
    ] {
        assert_eq!(
            extract_rich_payload(mt, st, "<msg />", "hello"),
            None,
            "({mt}, {st}) should not produce RichPayload"
        );
    }
}

#[test]
fn derive_rich_payload_from_text_handles_all_variants_and_regex_edge_cases() {
    // Edge case 1: Location POI containing parentheses + address
    assert_eq!(
        derive_rich_payload_from_text(
            48,
            0,
            "[位置] 星巴克(国贸店) (北京市朝阳区建国门外大街1号)",
            None,
            None,
        ),
        Some(RichPayload::Location {
            poi: Some("星巴克(国贸店)".into()),
            label: Some("北京市朝阳区建国门外大街1号".into()),
            lat: None,
            lng: None,
        })
    );
    // Edge case 2: Location POI containing parentheses with NO address
    assert_eq!(
        derive_rich_payload_from_text(48, 0, "[位置] 星巴克(国贸店)", None, None),
        Some(RichPayload::Location {
            poi: Some("星巴克(国贸店)".into()),
            label: None,
            lat: None,
            lng: None,
        })
    );
    // Edge case 3: Location POI with parens AND address with nested parens
    assert_eq!(
        derive_rich_payload_from_text(
            48,
            0,
            "[位置] 星巴克(国贸店) (北京市朝阳区(国贸桥))",
            None,
            None,
        ),
        Some(RichPayload::Location {
            poi: Some("星巴克(国贸店)".into()),
            label: Some("北京市朝阳区(国贸桥)".into()),
            lat: None,
            lng: None,
        })
    );
    // Live location share
    assert_eq!(
        derive_rich_payload_from_text(49, 17, "[位置共享] 我发起了位置共享", None, None),
        Some(RichPayload::Location {
            poi: Some("我发起了位置共享".into()),
            label: None,
            lat: None,
            lng: None,
        })
    );

    // Edge case 4: Hyphenated music title `"A-B - Artist"`
    assert_eq!(
        derive_rich_payload_from_text(
            49,
            3,
            "[音乐] A-B - Artist",
            Some("https://music.example.com/ab"),
            Some("QQ音乐"),
        ),
        Some(RichPayload::Music {
            title: "A-B".into(),
            artist: Some("Artist".into()),
            url: Some("https://music.example.com/ab".into()),
        })
    );
    // Edge case 5: Hyphenated music title with NO artist
    assert_eq!(
        derive_rich_payload_from_text(49, 3, "[音乐] Anti-Hero", None, None),
        Some(RichPayload::Music {
            title: "Anti-Hero".into(),
            artist: None,
            url: None,
        })
    );
    // Standard em-dash music title
    assert_eq!(
        derive_rich_payload_from_text(49, 3, "[音乐] A-B — Artist Name", None, None),
        Some(RichPayload::Music {
            title: "A-B".into(),
            artist: Some("Artist Name".into()),
            url: None,
        })
    );

    // Transfer subtypes from display text
    assert_eq!(
        derive_rich_payload_from_text(49, 2000, "[发起转账 ￥128.00] 房租", None, None),
        Some(RichPayload::Transfer {
            amount: Some("¥128.00".into()),
            memo: Some("房租".into()),
            pay_subtype: Some("1".into()),
            transfer_id: None,
            payer: None,
            receiver: None,
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(49, 2000, "[已收款 ¥128.00]", None, None),
        Some(RichPayload::Transfer {
            amount: Some("¥128.00".into()),
            memo: None,
            pay_subtype: Some("3".into()),
            transfer_id: None,
            payer: None,
            receiver: None,
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(49, 2000, "[已退还 ¥10.00]", None, None),
        Some(RichPayload::Transfer {
            amount: Some("¥10.00".into()),
            memo: None,
            pay_subtype: Some("4".into()),
            transfer_id: None,
            payer: None,
            receiver: None,
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(49, 2000, "[已过期 ¥5.00]", None, None),
        Some(RichPayload::Transfer {
            amount: Some("¥5.00".into()),
            memo: None,
            pay_subtype: Some("5".into()),
            transfer_id: None,
            payer: None,
            receiver: None,
        })
    );

    // RedPacket & group split
    assert_eq!(
        derive_rich_payload_from_text(49, 2001, "[微信红包] 新年快乐", None, None),
        Some(RichPayload::RedPacket {
            wish: Some("新年快乐".into()),
            is_group_split: false,
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(49, 2001, "[群收款] 球场费", None, None),
        Some(RichPayload::RedPacket {
            wish: Some("球场费".into()),
            is_group_split: true,
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(49, 2003, "[微信红包]", None, None),
        Some(RichPayload::RedPacket {
            wish: None,
            is_group_split: false,
        })
    );

    // ContactCard (personal + WeCom)
    assert_eq!(
        derive_rich_payload_from_text(42, 0, "[名片] Bob", None, None),
        Some(RichPayload::ContactCard {
            nickname: "Bob".into(),
            alias: None,
            username: None,
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(67, 0, "[企业微信名片] 售前客服 · 示例公司", None, None),
        Some(RichPayload::ContactCard {
            nickname: "售前客服".into(),
            alias: Some("示例公司".into()),
            username: None,
        })
    );

    // VoipCall
    assert_eq!(
        derive_rich_payload_from_text(50, 0, "[语音/视频通话]", None, None),
        Some(RichPayload::VoipCall {
            media_type: "voice".into(),
            text: "语音/视频通话".into(),
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(50, 0, "视频通话 03:20", None, None),
        Some(RichPayload::VoipCall {
            media_type: "video".into(),
            text: "视频通话 03:20".into(),
        })
    );

    // Channels (video & live)
    assert_eq!(
        derive_rich_payload_from_text(49, 51, "[视频号] 科普君: 量子计算", None, None),
        Some(RichPayload::Channels {
            author: Some("科普君".into()),
            title: Some("量子计算".into()),
            is_live: false,
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(49, 63, "[视频号直播] 晚间直播", None, None),
        Some(RichPayload::Channels {
            author: None,
            title: Some("晚间直播".into()),
            is_live: true,
        })
    );

    // MiniProgram
    assert_eq!(
        derive_rich_payload_from_text(49, 33, "[小程序 · 航旅纵横] 航班动态", None, None),
        Some(RichPayload::MiniProgram {
            app_name: Some("航旅纵横".into()),
            title: Some("航班动态".into()),
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(49, 36, "[小程序] 预约挂号", None, None),
        Some(RichPayload::MiniProgram {
            app_name: None,
            title: Some("预约挂号".into()),
        })
    );

    // Announcement & Gift
    assert_eq!(
        derive_rich_payload_from_text(49, 87, "[群公告] 本周停水通知", None, None),
        Some(RichPayload::Announcement {
            text: "本周停水通知".into(),
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(49, 124, "[微信礼物] 祝你开心", None, None),
        Some(RichPayload::Gift {
            title: "祝你开心".into(),
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(49, 124, "[微信礼物]", None, None),
        Some(RichPayload::Gift {
            title: "微信礼物".into(),
        })
    );

    // All non-music LINK_CARD_SUB_TYPES -> LinkCard, plus service-notice heuristics
    for &sub in &[4, 5, 24, 44, 53, 68, 92, 135] {
        let derived = derive_rich_payload_from_text(
            49,
            sub,
            "[链接] 示例标题 — 示例摘要",
            Some("https://example.com"),
            Some("示例来源"),
        );
        assert_eq!(
            derived,
            Some(RichPayload::LinkCard {
                title: "示例标题".into(),
                desc: Some("示例摘要".into()),
                url: Some("https://example.com".into()),
                source: Some("示例来源".into()),
                is_service_notice: false,
            }),
            "sub_type={sub} should derive LinkCard"
        );
    }
    assert_eq!(
        derive_rich_payload_from_text(49, 5, "[链接] 信用卡交易提醒 — 消费 ¥50", None, None),
        Some(RichPayload::LinkCard {
            title: "信用卡交易提醒".into(),
            desc: Some("消费 ¥50".into()),
            url: None,
            source: None,
            is_service_notice: true,
        })
    );
    assert!(is_service_notice_sender("notifymessage"));
    assert!(is_service_notice_sender("gh_3dfda90e39d6"));
    assert!(is_service_notice_sender("brandservicebox@hardcode"));
    assert!(!is_service_notice_sender("wxid_alice"));

    // Sticker & System
    assert_eq!(
        derive_rich_payload_from_text(47, 0, "[表情: 鼓掌]", None, None),
        Some(RichPayload::Sticker {
            md5: None,
            caption: Some("鼓掌".into()),
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(49, 8, "[表情]", None, None),
        Some(RichPayload::Sticker {
            md5: None,
            caption: None,
        })
    );
    assert_eq!(
        derive_rich_payload_from_text(10000, 0, "你撤回了一条消息", None, None),
        Some(RichPayload::System {
            text: "你撤回了一条消息".into(),
        })
    );

    // Non-rich type returns None
    assert_eq!(
        derive_rich_payload_from_text(1, 0, "普通文本", None, None),
        None
    );
}

#[test]
fn rich_payload_serde_uses_kind_tag_and_round_trips() {
    let payload = RichPayload::LinkCard {
        title: "文章标题".into(),
        desc: None,
        url: Some("https://example.com/a".into()),
        source: Some("公众号".into()),
        is_service_notice: false,
    };
    let json = serde_json::to_value(&payload).unwrap();
    assert_eq!(json["kind"], "link_card");
    assert_eq!(json["title"], "文章标题");
    assert!(json.get("desc").is_none());
    assert_eq!(json["url"], "https://example.com/a");
    assert_eq!(json["source"], "公众号");
    assert_eq!(json["is_service_notice"], false);
    let decoded: RichPayload = serde_json::from_value(json).unwrap();
    assert_eq!(decoded, payload);

    // Verify re-export via crate::wire / crate root
    let _: crate::RichPayload = decoded;
}

#[cfg(feature = "ts")]
#[test]
fn rich_payload_ts_rs_declaration_includes_kind_tag() {
    use ts_rs::{Config, TS};
    let decl = RichPayload::decl(&Config::default());
    assert!(decl.contains("\"kind\""), "TS decl missing kind tag: {decl}");
    assert!(decl.contains("\"transfer\""), "TS decl missing transfer: {decl}");
    assert!(decl.contains("\"link_card\""), "TS decl missing link_card: {decl}");
}

#[test]
fn sysmsgtemplate_resists_billion_laughs_and_caps_output() {
    let caps = HashMap::new();

    // 1. Mutually referencing links ("Billion Laughs" O((k+1)^N) under iterative replace)
    //    must expand in a single pass without re-scanning substituted values.
    let mut link_xml = String::new();
    let names = ["l0", "l1", "l2", "l3", "l4", "l5", "l6", "l7", "l8", "l9", "l10", "l11"];
    for (idx, name) in names.iter().enumerate() {
        let mut body = String::new();
        for (other_idx, other) in names.iter().enumerate() {
            if other_idx != idx {
                for _ in 0..4 {
                    body.push('$');
                    body.push_str(other);
                    body.push('$');
                }
            }
        }
        link_xml.push_str(&format!(
            r#"<link name="{name}" type="link_plain"><plain><![CDATA[{body}]]></plain></link>"#
        ));
    }
    let bomb_xml = format!(
        r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA[$l0$ $l1$ $l2$]]></template><link_list>{link_xml}</link_list></content_template></sysmsgtemplate></sysmsg>"#
    );
    let parsed = parse_rich_message(10002, 0, &bomb_xml, &caps)
        .readable_text
        .expect("sysmsgtemplate must still produce bounded text");
    assert!(
        parsed.len() <= 64 * 1024,
        "output exceeded 64 KiB cap: {} bytes",
        parsed.len()
    );
    // Single-pass expansion leaves substituted `$l1$` tokens verbatim rather than re-expanding them.
    assert!(parsed.contains("$l1$"));

    // 2. Single-link repetition blowup must respect the hard 64 KiB byte cap (including multi-byte UTF-8).
    let repeat_template = "$big$".repeat(4_000);
    let big_val = "中".repeat(500); // 1,500 bytes each -> 6 MiB uncapped
    let quadratic_xml = format!(
        r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA[{repeat_template}]]></template><link_list><link name="big" type="link_plain"><plain><![CDATA[{big_val}]]></plain></link></link_list></content_template></sysmsgtemplate></sysmsg>"#
    );
    let capped = parse_rich_message(10002, 0, &quadratic_xml, &caps)
        .readable_text
        .expect("capped template output must be Some");
    assert!(
        capped.len() <= 64 * 1024,
        "single-link repetition exceeded 64 KiB cap: {} bytes",
        capped.len()
    );
    assert!(capped.len() >= 64 * 1024 - 3);

    // 3. Literal `$` currency text before a valid `$name$` token must not swallow the token.
    let dollar_xml = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA[Paid $100 to $username$]]></template><link_list><link name="username" type="link_plain"><plain><![CDATA[Alice]]></plain></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
    assert_eq!(
        parse_rich_message(10002, 0, dollar_xml, &caps)
            .readable_text
            .as_deref(),
        Some("Paid $100 to Alice")
    );
}

#[test]
fn forwarded_record_caps_deep_direct_dataitem_nesting_and_item_count() {
    fn json_nesting_depth(val: &serde_json::Value) -> usize {
        match val.get("items").and_then(|v| v.as_array()) {
            Some(children) if !children.is_empty() => {
                1 + children.iter().map(json_nesting_depth).max().unwrap_or(0)
            }
            _ => 1,
        }
    }

    fn count_json_items(items: &[serde_json::Value]) -> usize {
        items
            .iter()
            .map(|v| {
                1 + v
                    .get("items")
                    .and_then(|c| c.as_array())
                    .map(|arr| count_json_items(arr))
                    .unwrap_or(0)
            })
            .sum()
    }

    // 1. 5,000-deep direct <dataitem> nesting must never stack-overflow during parse,
    //    JSON serialization, or drop.
    let depth = 5_000usize;
    let mut deep_xml = String::with_capacity(depth * 60 + 128);
    deep_xml.push_str("<msg><appmsg><title>Deep Forward</title><recordinfo><datalist>");
    for i in 0..depth {
        deep_xml.push_str(&format!(
            r#"<dataitem datatype="17" dataid="d{i}"><sourcename>U{i}</sourcename><datadesc>L{i}</datadesc>"#
        ));
    }
    for _ in 0..depth {
        deep_xml.push_str("</dataitem>");
    }
    deep_xml.push_str("</datalist></recordinfo></appmsg></msg>");

    let (title, items) = extract_forwarded_record(&deep_xml);
    assert_eq!(title.as_deref(), Some("Deep Forward"));
    assert_eq!(items.len(), 1);
    let max_depth = json_nesting_depth(&items[0]);
    assert!(
        max_depth <= 12,
        "direct <dataitem> nesting must be capped at <= 12, got {max_depth}"
    );
    let serialized = serde_json::to_string(&items).expect("bounded JSON must serialize cleanly");
    assert!(!serialized.is_empty());
    drop(items);

    // 2. Wide forward with > 500 items must cap total extracted items at 500.
    let mut wide_xml = String::from("<msg><appmsg><title>Wide Forward</title><recordinfo><datalist>");
    for i in 0..800usize {
        wide_xml.push_str(&format!(
            r#"<dataitem datatype="1" dataid="w{i}"><sourcename>User</sourcename><datadesc>Msg {i}</datadesc></dataitem>"#
        ));
    }
    wide_xml.push_str("</datalist></recordinfo></appmsg></msg>");
    let (_, wide_items) = extract_forwarded_record(&wide_xml);
    assert_eq!(
        count_json_items(&wide_items),
        500,
        "total forwarded items must be capped at 500"
    );
}
