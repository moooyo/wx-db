//! Shared SSRF-guarded HTTP client, public-IP DNS resolver, and bounded download helpers
//! used by offline article capture (`articles::fetch`) and sticker download (`wechat::emoticons`).
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::Policy,
    Client,
};
use url::{Host, Url};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundedReadError {
    Oversize,
    Transport,
}

/// Custom reqwest DNS resolver that rejects any non-public IP at connect time,
/// preventing DNS-rebinding TOCTOU between preflight validation and socket connect.
pub struct PublicIpResolver;

impl Resolve for PublicIpResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
                .collect();
            if addrs.is_empty() {
                return Err(std::io::Error::other(format!(
                    "DNS lookup returned no addresses for {host}"
                ))
                .into());
            }
            for addr in &addrs {
                if is_non_public_ip(addr.ip()) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("refusing non-public IP {} for host {host}", addr.ip()),
                    )
                    .into());
                }
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Check whether `host` matches an entry in `allowed_hosts`. Entries starting with `.` match any
/// proper subdomain (e.g., `.qpic.cn` matches `img.qpic.cn` but not `qpic.cn` or `evilqpic.cn`).
pub fn host_matches_allowlist(host: &str, allowed_hosts: &[String]) -> bool {
    let host_lc = host.to_ascii_lowercase();
    allowed_hosts.iter().any(|h| {
        let h_lc = h.to_ascii_lowercase();
        if h_lc.starts_with('.') {
            host_lc.ends_with(&h_lc) && host_lc.len() > h_lc.len()
        } else {
            host_lc == h_lc
        }
    })
}

/// Zero-network preflight validation of URL scheme, host allowlist, and literal non-public IPs.
/// Domain DNS resolution and resolved-IP verification happen asynchronously at connect time via
/// [`PublicIpResolver`], avoiding blocking DNS calls on Tokio workers and DNS-rebinding TOCTOU.
pub fn validate_target_url(
    url: &Url,
    allowed_hosts: &[String],
    allow_private_ips: bool,
) -> Result<()> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "unsupported URL scheme {}",
        url.scheme()
    );
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL missing host"))?
        .to_ascii_lowercase();
    ensure!(
        host_matches_allowlist(&host, allowed_hosts),
        "host {host:?} is not in allowlist"
    );

    if !allow_private_ips {
        match url.host() {
            Some(Host::Ipv4(v4)) if is_non_public_ip(IpAddr::V4(v4)) => {
                bail!("refusing non-public IP {v4} for host {host}");
            }
            Some(Host::Ipv6(v6)) if is_non_public_ip(IpAddr::V6(v6)) => {
                bail!("refusing non-public IP {v6} for host {host}");
            }
            Some(Host::Domain(d))
                if d.eq_ignore_ascii_case("localhost")
                    || d.to_ascii_lowercase().ends_with(".localhost") =>
            {
                bail!("refusing localhost host {host}");
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn build_allowlisted_client(
    allowed_hosts: Vec<String>,
    allow_private_ips: bool,
    max_redirects: usize,
    user_agent: &str,
    default_timeout: Option<Duration>,
) -> Result<Client> {
    let redirect = Policy::custom(move |attempt| {
        if attempt.previous().len() >= max_redirects {
            return attempt.error(anyhow!("too many redirects"));
        }
        if let Err(err) = validate_target_url(attempt.url(), &allowed_hosts, allow_private_ips) {
            return attempt.error(err);
        }
        attempt.follow()
    });
    let mut builder = Client::builder()
        .redirect(redirect)
        .retry(reqwest::retry::never())
        .no_proxy()
        .user_agent(user_agent);
    if let Some(t) = default_timeout {
        builder = builder.timeout(t);
    }
    if !allow_private_ips {
        builder = builder.dns_resolver(Arc::new(PublicIpResolver));
    }
    builder.build().context("failed to build HTTP client")
}

/// Stream a `reqwest::Response` body into memory up to `max_bytes`, rejecting oversized payloads
/// early via `Content-Length` or incremental chunk checks.
pub async fn read_bounded_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, BoundedReadError> {
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(BoundedReadError::Oversize);
        }
    }
    let initial_cap = resp
        .content_length()
        .map(|cl| (cl as usize).min(max_bytes))
        .unwrap_or(0);
    let mut out = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| BoundedReadError::Transport)?
    {
        if out.len() + chunk.len() > max_bytes {
            return Err(BoundedReadError::Oversize);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT / Tailscale 100.64.0.0/10
                || (o[0] == 198 && (o[1] & 0xfe) == 18) // Benchmark 198.18.0.0/15
                || o[0] >= 240 // Reserved / Class E
        }
        IpAddr::V6(v6) => {
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_non_public_ip(IpAddr::V4(mapped_v4));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0) // IPv4-compatible ::/96
                || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0) // NAT64 64:ff9b::/96
                || (seg[0] & 0xfe00) == 0xfc00 // Unique local fc00::/7
                || (seg[0] & 0xffc0) == 0xfe80 // Link-local fe80::/10
                || (seg[0] & 0xffc0) == 0xfec0 // Deprecated site-local fec0::/10
                || (seg[0] == 0x2001 && seg[1] == 0x0db8) // Documentation 2001:db8::/32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn non_public_ip_blocks_private_cgnat_and_v4_mapped_v6() {
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 1, 2))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(is_non_public_ip(IpAddr::V6(
            "::ffff:10.0.0.1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(is_non_public_ip(IpAddr::V6(
            "fc00::1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(is_non_public_ip(IpAddr::V6(
            "fe80::1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(is_non_public_ip(IpAddr::V6(
            "fec0::1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(is_non_public_ip(IpAddr::V6(
            "64:ff9b::127.0.0.1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(is_non_public_ip(IpAddr::V6(
            "::10.0.0.1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(!is_non_public_ip(IpAddr::V6(
            "2606:4700:4700::1111".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(!is_non_public_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_non_public_ip(IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))));
    }

    #[test]
    fn validate_target_url_rejects_literal_private_ips_without_dns() {
        let allowed = vec!["127.0.0.1".to_string(), "localhost".to_string()];
        assert!(validate_target_url(
            &Url::parse("http://127.0.0.1/test").unwrap(),
            &allowed,
            false
        )
        .is_err());
        assert!(validate_target_url(
            &Url::parse("http://localhost/test").unwrap(),
            &allowed,
            false
        )
        .is_err());
        assert!(validate_target_url(
            &Url::parse("http://127.0.0.1/test").unwrap(),
            &allowed,
            true
        )
        .is_ok());
    }

    #[test]
    fn build_allowlisted_client_succeeds_with_no_proxy() {
        let client = build_allowlisted_client(
            vec!["mmbiz.qpic.cn".to_string()],
            false,
            3,
            "wx-db-test",
            Some(Duration::from_secs(5)),
        );
        assert!(client.is_ok());
    }
}
