//! Lightweight ~150-line WeChat push & shared-card XML extractor and URL normalizer.
use quick_xml::{events::Event, Reader};
use url::Url;

use crate::wire::sha256_bytes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedPushItem {
    pub item_index: i64,
    pub canonical_key: String,
    pub canonical_url: String,
    pub fetch_url: String,
    pub title: Option<String>,
    pub digest: Option<String>,
    pub author: Option<String>,
    pub cover_url: Option<String>,
    pub pub_time: Option<i64>,
}

const STRIP_PARAMS: &[&str] = &[
    "chksm",
    "scene",
    "mpshare",
    "srcid",
    "sharer_sharetime",
    "sharer_shareid",
    "pass_ticket",
    "key",
    "uin",
    "exportkey",
    "devicetype",
    "version",
    "lang",
    "nettype",
    "ascene",
    "fontScale",
    "wx_header",
    "poc_token",
];

/// Normalize an observed WeChat article URL into `(canonical_key, canonical_url, fetch_url)`.
pub fn normalize_article_url(raw: &str) -> Option<(String, String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();

    if host == "mp.weixin.qq.com" {
        let mut biz = None;
        let mut mid = None;
        let mut idx = None;
        let mut sn = None;
        let mut chksm = None;
        for (k, v) in parsed.query_pairs() {
            match k.as_ref() {
                "__biz" if !v.is_empty() => biz = Some(v.into_owned()),
                "mid" | "appmsgid" if !v.is_empty() => mid = Some(v.into_owned()),
                "idx" | "itemidx" if !v.is_empty() => idx = Some(v.into_owned()),
                "sn" if !v.is_empty() => sn = Some(v.into_owned()),
                "chksm" if !v.is_empty() => chksm = Some(v.into_owned()),
                _ => {}
            }
        }
        if let (Some(b), Some(m), Some(i)) = (biz, mid, idx) {
            let key = format!("mp:{b}:{m}:{i}");
            let canon = format!("https://mp.weixin.qq.com/s?__biz={b}&mid={m}&idx={i}");
            let mut fetch = canon.clone();
            if let Some(s) = sn {
                fetch.push_str("&sn=");
                fetch.push_str(&s);
            }
            if let Some(c) = chksm {
                fetch.push_str("&chksm=");
                fetch.push_str(&c);
            }
            return Some((key, canon, fetch));
        }
        let path = parsed.path().trim_end_matches('/');
        if let Some(slug) = path.strip_prefix("/s/") {
            if !slug.is_empty() && !slug.contains('/') {
                let key = format!("mp:s:{slug}");
                let canon = format!("https://mp.weixin.qq.com/s/{slug}");
                return Some((key, canon.clone(), canon));
            }
        }
    }

    // Fallback for generic HTTPS article URLs (e.g. manual MHTML imports).
    let mut clean = parsed.clone();
    let kept: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| !STRIP_PARAMS.iter().any(|s| s.eq_ignore_ascii_case(k)))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        clean.set_query(None);
    } else {
        let mut pairs = clean.query_pairs_mut();
        pairs.clear();
        for (k, v) in kept {
            pairs.append_pair(&k, &v);
        }
    }
    clean.set_fragment(None);
    let canon = clean.to_string();
    let key = format!("url:{}", &sha256_bytes(canon.as_bytes())[..32]);
    Some((key, canon.clone(), canon))
}

#[derive(Default)]
struct RawItem {
    title: Option<String>,
    digest: Option<String>,
    url: Option<String>,
    author: Option<String>,
    cover: Option<String>,
    pub_time: Option<i64>,
}

/// Extract all article items from a WeChat `<appmsg>` / `<mmreader>` XML payload.
///
/// Handles both multi-item official-account push cards (`biz_message_*.db`) and single
/// shared article cards (`sub_type = 5`) in private/group chats.
pub fn extract_push_articles(xml: &str) -> Vec<ExtractedPushItem> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut stack: Vec<String> = Vec::new();
    let mut outer = RawItem::default();
    let mut nested: Vec<RawItem> = Vec::new();
    let mut cur_item: Option<RawItem> = None;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "item" && stack.iter().any(|t| t == "mmreader" || t == "category") {
                    cur_item = Some(RawItem::default());
                }
                stack.push(tag);
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "item" {
                    if let Some(it) = cur_item.take() {
                        nested.push(it);
                    }
                }
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if let Ok(txt) = e.unescape() {
                    let s = txt.trim();
                    if !s.is_empty() {
                        assign_field(&stack, cur_item.as_mut(), &mut outer, s);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let s = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                if !s.is_empty() {
                    assign_field(&stack, cur_item.as_mut(), &mut outer, &s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let raw_items: Vec<RawItem> = if !nested.is_empty() {
        // Include outer head only if its normalized canonical_key differs from nested[0].
        // When both refer to the same article, preserve outer's signed `chksm=` URL if nested[0] lacks it.
        let mut list = nested;
        if let Some(outer_url) = outer.url.as_deref() {
            if let Some((okey, _, ofetch)) = normalize_article_url(outer_url) {
                let first_norm = list
                    .first()
                    .and_then(|n| n.url.as_deref())
                    .and_then(normalize_article_url);
                match first_norm {
                    Some((k, _, nfetch)) if k == okey => {
                        if ofetch.contains("chksm=") && !nfetch.contains("chksm=") {
                            list[0].url = outer.url;
                        }
                    }
                    _ => {
                        list.insert(0, outer);
                    }
                }
            }
        }
        list
    } else if outer.url.is_some() {
        vec![outer]
    } else {
        Vec::new()
    };

    let mut out = Vec::new();
    for (idx, it) in raw_items.into_iter().enumerate() {
        let Some(raw_url) = it.url else {
            continue;
        };
        let Some((canonical_key, canonical_url, fetch_url)) = normalize_article_url(&raw_url)
        else {
            continue;
        };
        // Only auto-collect mp.weixin.qq.com article links from pushes/shares.
        if !canonical_key.starts_with("mp:") {
            continue;
        }
        out.push(ExtractedPushItem {
            item_index: idx as i64,
            canonical_key,
            canonical_url,
            fetch_url,
            title: it.title,
            digest: it.digest,
            author: it.author,
            cover_url: it.cover,
            pub_time: it.pub_time,
        });
    }
    out
}

fn assign_field(stack: &[String], cur_item: Option<&mut RawItem>, outer: &mut RawItem, val: &str) {
    let Some(leaf) = stack.last().map(String::as_str) else {
        return;
    };
    let target = if let Some(it) = cur_item {
        it
    } else if stack.len() >= 2 && stack[stack.len() - 2] == "appmsg" {
        outer
    } else {
        return;
    };
    match leaf {
        "title" if target.title.is_none() => target.title = Some(val.to_string()),
        "des" | "digest" | "summary" if target.digest.is_none() => {
            target.digest = Some(val.to_string())
        }
        "url" if target.url.is_none() => target.url = Some(val.to_string()),
        "author" if target.author.is_none() => target.author = Some(val.to_string()),
        "cover" | "thumburl" if target.cover.is_none() => target.cover = Some(val.to_string()),
        "pub_time" if target.pub_time.is_none() => target.pub_time = val.parse::<i64>().ok(),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_multi_item_push_and_normalizes_urls() {
        let xml = r#"<msg><appmsg>
            <title>Head Title</title>
            <url>https://mp.weixin.qq.com/s?__biz=MzA=&amp;mid=100&amp;idx=1&amp;sn=abc&amp;chksm=999</url>
            <mmreader><category>
                <item><title>Head Title</title><url>https://mp.weixin.qq.com/s?__biz=MzA=&amp;mid=100&amp;idx=1&amp;sn=abc&amp;scene=0</url><pub_time>1700000000</pub_time></item>
                <item><title>Second Post</title><url>https://mp.weixin.qq.com/s/ShortSlug123</url><digest>Summary 2</digest></item>
            </category></mmreader>
        </appmsg></msg>"#;
        let items = extract_push_articles(xml);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].canonical_key, "mp:MzA=:100:1");
        assert!(items[0].fetch_url.contains("sn=abc"));
        assert!(
            items[0].fetch_url.contains("chksm=999"),
            "outer signed chksm= URL must be preserved when nested[0] lacks chksm="
        );
        assert_eq!(items[0].pub_time, Some(1700000000));
        assert!(!items[0].canonical_url.contains("chksm"));
        // When nested[0] already has chksm=, keep nested[0]'s own URL.
        let xml_nested_signed = r#"<msg><appmsg>
            <title>Head Title</title>
            <url>https://mp.weixin.qq.com/s?__biz=MzA=&amp;mid=100&amp;idx=1&amp;sn=abc&amp;chksm=999</url>
            <mmreader><category>
                <item><title>Head Title</title><url>https://mp.weixin.qq.com/s?__biz=MzA=&amp;mid=100&amp;idx=1&amp;sn=abc&amp;chksm=111</url></item>
            </category></mmreader>
        </appmsg></msg>"#;
        let signed_items = extract_push_articles(xml_nested_signed);
        assert_eq!(signed_items.len(), 1);
        assert!(signed_items[0].fetch_url.contains("chksm=111"));
        // Verify chksm is preserved in fetch_url when present on the item URL.
        let (_, _, fetch_with_chksm) = normalize_article_url(
            "http://mp.weixin.qq.com/s?__biz=MzA=&mid=100&idx=1&sn=abc&chksm=999&scene=0",
        )
        .unwrap();
        assert!(fetch_with_chksm.starts_with("https://"));
        assert!(fetch_with_chksm.contains("chksm=999"));
        assert!(!fetch_with_chksm.contains("scene=0"));
        assert_eq!(items[1].canonical_key, "mp:s:ShortSlug123");
        assert_eq!(items[1].title.as_deref(), Some("Second Post"));
    }
}
