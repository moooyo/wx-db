//! Credential-stripping URL sanitizer and O(log N) URL identity keys.
use super::{
    Gap, GapKind, LocatedValue, RedactionKind, RedactionRecord, MAX_GAPS, MAX_REDACTIONS,
    MAX_URL_BYTES,
};
use std::collections::BTreeMap;
use url::Url;

const CREDENTIAL_PARAMS: &[&str] = &[
    "pass_ticket",
    "exportkey",
    "uin",
    "access_token",
    "auth_token",
    "session_token",
    "session_id",
    "sessionid",
    "cookie",
    "authorization",
    "password",
    "passwd",
    "pwd",
    "secret",
    "client_secret",
    "api_key",
    "apikey",
    "wx_token",
];

const VOLATILE_WX_PARAMS: &[&str] = &[
    "chksm",
    "scene",
    "from",
    "isappinstalled",
    "mpshare",
    "srcid",
    "subscene",
    "clicktime",
    "enterid",
    "ascene",
    "fasttmpl_type",
    "fasttmpl_fullversion",
    "fasttmpl_flag",
    "realreporttime",
    "sharer_shareinfo",
    "sharer_shareinfo_first",
    "poc_token",
    "version",
    "lang",
    "nettype",
    "fontscale",
];

pub(crate) enum SanitizedUrl {
    Http {
        located: LocatedValue,
        info: Box<UrlInfo>,
    },
    WeixinInternal,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UrlKind {
    WeChatLong,
    Ambiguous,
    WeChatShort,
    WeChatWrapper,
    WeChatService,
    GenericRoot,
    GenericArticle,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum UrlKey {
    WeChatLong(
        String,
        String,
        String,
        String,
        BTreeMap<String, Vec<String>>,
    ),
    WeChatShort(String, BTreeMap<String, Vec<String>>),
    Generic(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum BaseKey {
    WeChatCoords(String, String, String),
    WeChatShortCode(String),
    GenericPath(String, String),
}

#[derive(Debug, Clone)]
pub(crate) struct UrlInfo {
    pub kind: UrlKind,
    pub exact_key: Option<UrlKey>,
    pub base_key: Option<BaseKey>,
}

pub(crate) fn sanitize_url(
    raw: &LocatedValue,
    redactions: &mut Vec<RedactionRecord>,
    gaps: &mut Vec<Gap>,
) -> SanitizedUrl {
    let trimmed = raw.value.trim();
    if trimmed.len() > MAX_URL_BYTES {
        push_gap(
            gaps,
            GapKind::InvalidUrl,
            &raw.path,
            "URL exceeds length limit",
        );
        return SanitizedUrl::Rejected;
    }
    let mut parsed = match Url::parse(trimmed) {
        Ok(u) => u,
        Err(_) => {
            push_gap(gaps, GapKind::InvalidUrl, &raw.path, "unparseable URL");
            return SanitizedUrl::Rejected;
        }
    };
    match parsed.scheme() {
        "http" | "https" => {}
        "weixin" => {
            push_gap(
                gaps,
                GapKind::UnsupportedUrlScheme,
                &raw.path,
                "non-HTTP 'weixin://' scheme",
            );
            return SanitizedUrl::WeixinInternal;
        }
        other => {
            push_gap(
                gaps,
                GapKind::UnsupportedUrlScheme,
                &raw.path,
                format!("unsupported URL scheme '{other}'"),
            );
            return SanitizedUrl::Rejected;
        }
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        push_redaction(redactions, &raw.path, RedactionKind::UrlUserinfo, None);
    }

    let is_mp = parsed
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("mp.weixin.qq.com"));
    if let Some(raw_query) = parsed.query().map(str::to_string) {
        let segs: Vec<&str> = raw_query.split('&').collect();
        let wx_session = segs
            .iter()
            .any(|s| matches!(decode_key(s).as_str(), "uin" | "pass_ticket" | "exportkey"));
        let mut kept = Vec::with_capacity(segs.len());
        let mut changed = false;
        for seg in segs {
            if seg.is_empty() {
                kept.push(seg);
                continue;
            }
            let key_lc = decode_key(seg);
            let is_cred = CREDENTIAL_PARAMS.contains(&key_lc.as_str())
                || (key_lc == "key" && (is_mp || wx_session));
            if is_cred {
                changed = true;
                push_redaction(
                    redactions,
                    &raw.path,
                    RedactionKind::UrlCredentialParam,
                    Some(key_lc),
                );
            } else {
                // Unknown and non-credential query parameters stay verbatim.
                kept.push(seg);
            }
        }
        if changed {
            if kept.iter().all(|s| s.is_empty()) {
                parsed.set_query(None);
            } else {
                parsed.set_query(Some(&kept.join("&")));
            }
        }
    }

    let info = classify_url(&parsed);
    SanitizedUrl::Http {
        located: LocatedValue {
            path: raw.path.clone(),
            value: parsed.to_string(),
        },
        info: Box::new(info),
    }
}

fn decode_key(segment: &str) -> String {
    let raw_key = segment.split('=').next().unwrap_or("");
    url::form_urlencoded::parse(raw_key.as_bytes())
        .next()
        .map(|(k, _)| k.to_ascii_lowercase())
        .unwrap_or_else(|| raw_key.to_ascii_lowercase())
}

fn classify_url(u: &Url) -> UrlInfo {
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    let path = u.path().to_string();
    let no_keys = |kind| UrlInfo {
        kind,
        exact_key: None,
        base_key: None,
    };

    if matches!(
        host.as_str(),
        "pay.weixin.qq.com" | "kf.qq.com" | "weixin110.qq.com"
    ) {
        return no_keys(UrlKind::WeChatService);
    }
    if host == "mp.weixin.qq.com" {
        if path == "/mp/wappay" || path.starts_with("/mp/wappay/") {
            return no_keys(UrlKind::WeChatService);
        }
        if matches!(
            path.as_str(),
            "" | "/"
                | "/mp/profile_ext"
                | "/mp/homepage"
                | "/mp/appmsgalbum"
                | "/mp/getmasssendmsg"
                | "/mp/wap"
        ) {
            return no_keys(UrlKind::WeChatWrapper);
        }
        if path == "/s" || path == "/mp/appmsg/show" {
            let (mut biz, mut mid, mut idx, mut sn) = (None, None, None, None);
            let mut extra: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (k, v) in u.query_pairs() {
                let field = match k.as_ref() {
                    "__biz" => &mut biz,
                    "mid" | "appmsgid" => &mut mid,
                    "idx" | "itemidx" => &mut idx,
                    "sn" | "sign" => &mut sn,
                    key if VOLATILE_WX_PARAMS.contains(&key) => continue,
                    _ => {
                        extra
                            .entry(k.into_owned())
                            .or_default()
                            .push(v.into_owned());
                        continue;
                    }
                };
                // Never let the last occurrence silently override a contradictory coordinate.
                if v.is_empty() || field.is_some() {
                    return no_keys(UrlKind::Ambiguous);
                }
                *field = Some(v.into_owned());
            }
            if let (Some(biz), Some(mid), Some(idx), Some(sn)) = (biz, mid, idx, sn) {
                return UrlInfo {
                    kind: UrlKind::WeChatLong,
                    base_key: Some(BaseKey::WeChatCoords(biz.clone(), mid.clone(), idx.clone())),
                    exact_key: Some(UrlKey::WeChatLong(biz, mid, idx, sn, extra)),
                };
            }
        }
        if let Some(code) = path
            .strip_prefix("/s/")
            .map(|s| s.trim_end_matches('/'))
            .filter(|c| !c.is_empty() && !c.contains('/'))
        {
            let mut extra: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (k, v) in u.query_pairs() {
                if !VOLATILE_WX_PARAMS.contains(&k.as_ref()) {
                    extra
                        .entry(k.into_owned())
                        .or_default()
                        .push(v.into_owned());
                }
            }
            return UrlInfo {
                kind: UrlKind::WeChatShort,
                base_key: Some(BaseKey::WeChatShortCode(code.to_string())),
                exact_key: Some(UrlKey::WeChatShort(code.to_string(), extra)),
            };
        }
    }
    if host == "weixin.qq.com" && (path.is_empty() || path == "/") {
        return no_keys(UrlKind::WeChatWrapper);
    }

    let mut hpq = format!("{}://{host}", u.scheme());
    if let Some(port) = u.port() {
        hpq.push_str(&format!(":{port}"));
    }
    hpq.push_str(&path);
    if let Some(q) = u.query() {
        hpq.push('?');
        hpq.push_str(q);
    }
    UrlInfo {
        kind: if path.is_empty() || path == "/" {
            UrlKind::GenericRoot
        } else {
            UrlKind::GenericArticle
        },
        exact_key: Some(UrlKey::Generic(hpq)),
        base_key: Some(BaseKey::GenericPath(host, path)),
    }
}

pub(crate) fn push_gap(gaps: &mut Vec<Gap>, kind: GapKind, path: &str, detail: impl Into<String>) {
    if gaps.len() < MAX_GAPS {
        gaps.push(Gap {
            kind,
            path: path.to_string(),
            detail: detail.into(),
        });
    }
}

pub(crate) fn push_redaction(
    redactions: &mut Vec<RedactionRecord>,
    path: &str,
    kind: RedactionKind,
    field: Option<String>,
) {
    if redactions.len() < MAX_REDACTIONS {
        redactions.push(RedactionRecord {
            path: path.to_string(),
            kind,
            field,
        });
    }
}
