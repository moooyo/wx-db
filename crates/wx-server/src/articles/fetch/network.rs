use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use reqwest::{header, redirect, Client, StatusCode};
use tokio::{sync::Mutex as AsyncMutex, time::Instant};
use url::Url;

use crate::net_guard;

const MAX_REDIRECTS: usize = 5;
const PAGE_GAP: Duration = Duration::from_secs(3);
const IMAGE_GAP: Duration = Duration::from_secs(2);
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(3600);
const INTERMITTENT_CHALLENGE_PAUSE: Duration = Duration::from_secs(5 * 60);
const CHALLENGE_PAUSE: Duration = Duration::from_secs(24 * 3600);
const SUSTAINED_VERIFY_SCRIPT_THRESHOLD: u32 = 2;
const ARTICLE_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Default)]
pub struct ArticleRequestGate {
    page: AsyncMutex<Option<Instant>>,
    image: AsyncMutex<Option<Instant>>,
    pauses: Mutex<HashMap<String, i64>>,
    consecutive_verify_scripts: Mutex<HashMap<String, u32>>,
}

impl ArticleRequestGate {
    fn paused_until(&self, host: &str) -> Option<i64> {
        let now = crate::db::now_ms();
        let mut pauses = self.pauses.lock().expect("article host pauses");
        pauses.retain(|_, until| *until > now);
        pauses.get(host).copied()
    }

    fn pause(&self, host: &str, duration: Duration) {
        let now = crate::db::now_ms();
        let until = now.saturating_add(i64::try_from(duration.as_millis()).unwrap_or(i64::MAX));
        let mut pauses = self.pauses.lock().expect("article host pauses");
        let saved = pauses.entry(host.to_owned()).or_default();
        *saved = (*saved).max(until);
    }

    pub(super) fn pause_challenge(&self, host: &str) {
        self.pause(host, CHALLENGE_PAUSE);
    }

    /// Records a JS-rendered `secitptpage/verify.html` challenge on a signed/short URL.
    /// An isolated hit pauses briefly (5 min) while consecutive hits escalate to the 24-hour pause.
    /// Returns `true` when escalated to the sustained 24-hour pause.
    pub(super) fn note_verify_script_challenge(&self, host: &str) -> bool {
        let streak = {
            let mut counts = self
                .consecutive_verify_scripts
                .lock()
                .expect("article verify script streaks");
            let entry = counts.entry(host.to_owned()).or_default();
            *entry = entry.saturating_add(1);
            *entry
        };
        if streak >= SUSTAINED_VERIFY_SCRIPT_THRESHOLD {
            self.pause_challenge(host);
            true
        } else {
            self.pause(host, INTERMITTENT_CHALLENGE_PAUSE);
            false
        }
    }

    pub(super) fn clear_verify_script_streak(&self, host: &str) {
        let mut counts = self
            .consecutive_verify_scripts
            .lock()
            .expect("article verify script streaks");
        counts.remove(host);
    }
}

#[derive(Clone, Copy)]
pub(super) enum RequestKind {
    Page,
    Image,
}

#[derive(Debug)]
pub(super) enum FetchErr {
    Oversize,
    Other,
    Budget,
    Paused,
}

#[derive(Default)]
pub(super) struct DownloadStats {
    pub bytes: u64,
    pub rate_limited: usize,
    pub budget_exhausted: bool,
    pub paused: bool,
}

pub(super) struct ArticleHttp<'a> {
    client: Client,
    gate: &'a ArticleRequestGate,
    page_hosts: &'a [String],
    image_hosts: Vec<String>,
    allow_private_ips: bool,
    deadline: Option<Instant>,
}

pub(super) struct Download {
    pub bytes: Vec<u8>,
    pub host: String,
}

impl<'a> ArticleHttp<'a> {
    pub fn new(policy: &'a super::FetchPolicy, deadline: Option<Instant>) -> Result<Self> {
        // Each hop goes through the same gate and destination validation. In particular,
        // never let the client create unmetered redirects or transport retries.
        let mut builder = Client::builder()
            .redirect(redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .user_agent(ARTICLE_USER_AGENT);
        if !policy.allow_private_ips {
            builder = builder.dns_resolver(std::sync::Arc::new(net_guard::PublicIpResolver));
        }
        Ok(Self {
            client: builder.build().context("build article HTTP client")?,
            gate: &policy.request_gate,
            page_hosts: &policy.allowed_hosts,
            image_hosts: policy.image_hosts(),
            allow_private_ips: policy.allow_private_ips,
            deadline,
        })
    }

    pub fn budget_exhausted(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    pub async fn fetch(
        &self,
        kind: RequestKind,
        raw_url: &str,
        max_bytes: usize,
        timeout: Duration,
        stats: &mut DownloadStats,
    ) -> std::result::Result<Download, FetchErr> {
        if self.budget_exhausted() {
            stats.budget_exhausted = true;
            return Err(FetchErr::Budget);
        }
        let (lane, gap, allowed_hosts) = match kind {
            RequestKind::Page => (&self.gate.page, PAGE_GAP, self.page_hosts),
            RequestKind::Image => (&self.gate.image, IMAGE_GAP, self.image_hosts.as_slice()),
        };
        let mut url = Url::parse(raw_url).map_err(|_| FetchErr::Other)?;
        let fetch = async {
            let mut last_request = lane.lock().await;
            let mut remaining = MAX_REDIRECTS;
            loop {
                net_guard::validate_target_url(&url, allowed_hosts, self.allow_private_ips)
                    .map_err(|_| FetchErr::Other)?;
                let host = url.host_str().ok_or(FetchErr::Other)?;
                if self.gate.paused_until(host).is_some() {
                    return Err(FetchErr::Paused);
                }
                if let Some(last) = *last_request {
                    tokio::time::sleep_until(last + gap).await;
                }
                if self.budget_exhausted() {
                    return Err(FetchErr::Budget);
                }
                if self.gate.paused_until(host).is_some() {
                    return Err(FetchErr::Paused);
                }
                *last_request = Some(Instant::now());
                let mut response = self
                    .client
                    .get(url.clone())
                    .header(
                        header::ACCEPT,
                        match kind {
                            RequestKind::Page => "text/html,application/xhtml+xml",
                            RequestKind::Image => "image/*",
                        },
                    )
                    .header(header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9")
                    .timeout(timeout)
                    .send()
                    .await
                    .map_err(|_| FetchErr::Other)?;
                let status = response.status();
                if status == StatusCode::TOO_MANY_REQUESTS {
                    let delay = retry_after(
                        response.headers().get(header::RETRY_AFTER),
                        SystemTime::now(),
                    );
                    self.gate.pause(host, delay);
                    stats.rate_limited += 1;
                    return Err(FetchErr::Paused);
                }
                if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                    if remaining == 0 {
                        return Err(FetchErr::Other);
                    }
                    let location = response
                        .headers()
                        .get(header::LOCATION)
                        .and_then(|value| value.to_str().ok())
                        .ok_or(FetchErr::Other)?;
                    url = url.join(location).map_err(|_| FetchErr::Other)?;
                    remaining -= 1;
                    continue;
                }
                if !status.is_success() {
                    return Err(FetchErr::Other);
                }
                if response
                    .content_length()
                    .is_some_and(|size| size > max_bytes as u64)
                {
                    return Err(FetchErr::Oversize);
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(|_| FetchErr::Other)? {
                    stats.bytes += chunk.len() as u64;
                    if bytes.len().saturating_add(chunk.len()) > max_bytes {
                        return Err(FetchErr::Oversize);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                return Ok(Download {
                    bytes,
                    host: host.to_owned(),
                });
            }
        };
        let result = if let Some(deadline) = self.deadline {
            tokio::time::timeout_at(deadline, fetch)
                .await
                .unwrap_or(Err(FetchErr::Budget))
        } else {
            fetch.await
        };
        match &result {
            Err(FetchErr::Budget) => stats.budget_exhausted = true,
            Err(FetchErr::Paused) => stats.paused = true,
            _ => {}
        }
        result
    }
}

fn retry_after(value: Option<&header::HeaderValue>, now: SystemTime) -> Duration {
    value
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .parse::<u64>()
                .ok()
                .map(Duration::from_secs)
                .or_else(|| {
                    httpdate::parse_http_date(value)
                        .ok()
                        .map(|time| time.duration_since(now).unwrap_or_default())
                })
        })
        .unwrap_or(DEFAULT_RETRY_AFTER)
        .max(Duration::from_secs(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};
    use std::sync::{Arc, Mutex};

    #[test]
    fn retry_after_handles_seconds_dates_and_missing_headers() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(
            retry_after(Some(&header::HeaderValue::from_static("90")), now),
            Duration::from_secs(90)
        );
        let date =
            header::HeaderValue::from_str(&httpdate::fmt_http_date(now + Duration::from_secs(120)))
                .unwrap();
        assert_eq!(retry_after(Some(&date), now), Duration::from_secs(120));
        assert_eq!(retry_after(None, now), DEFAULT_RETRY_AFTER);
    }

    #[tokio::test]
    async fn redirects_are_paced_and_retry_after_is_shared_with_refills() -> Result<()> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ua = Arc::new(Mutex::new(None));
        let redirect_seen = Arc::clone(&seen);
        let redirect_ua = Arc::clone(&seen_ua);
        let limited_seen = Arc::clone(&seen);
        let app = Router::new()
            .route(
                "/go",
                get(move |headers: axum::http::HeaderMap| {
                    redirect_seen.lock().unwrap().push(Instant::now());
                    *redirect_ua.lock().unwrap() = headers
                        .get(header::USER_AGENT)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    async { (StatusCode::FOUND, [(header::LOCATION, "/limited")]) }
                }),
            )
            .route(
                "/limited",
                get(move || {
                    limited_seen.lock().unwrap().push(Instant::now());
                    async { (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")]) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let policy = super::super::FetchPolicy {
            allowed_hosts: vec!["127.0.0.1".into()],
            allow_private_ips: true,
            ..Default::default()
        };
        let mut stats = DownloadStats::default();
        let first = ArticleHttp::new(&policy, None)?;
        assert!(matches!(
            first
                .fetch(
                    RequestKind::Image,
                    &format!("{base}/go"),
                    1024,
                    Duration::from_secs(2),
                    &mut stats
                )
                .await,
            Err(FetchErr::Paused)
        ));
        assert_eq!(stats.rate_limited, 1);
        let next = ArticleHttp::new(&policy, None)?;
        assert!(matches!(
            next.fetch(
                RequestKind::Page,
                &format!("{base}/go"),
                1024,
                Duration::from_secs(2),
                &mut stats
            )
            .await,
            Err(FetchErr::Paused)
        ));
        assert_eq!(stats.rate_limited, 1);
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert!(seen[1] - seen[0] >= IMAGE_GAP - Duration::from_millis(100));
        }
        let deadline = ArticleHttp::new(&policy, Some(Instant::now()))?;
        assert!(matches!(
            deadline
                .fetch(
                    RequestKind::Image,
                    &format!("{base}/go"),
                    1024,
                    Duration::from_secs(2),
                    &mut stats
                )
                .await,
            Err(FetchErr::Budget)
        ));
        assert!(stats.budget_exhausted);
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(
            seen_ua.lock().unwrap().as_deref(),
            Some(ARTICLE_USER_AGENT)
        );
        server.abort();
        Ok(())
    }
}
