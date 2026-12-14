use std::collections::HashSet;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use reqwest::header::CONTENT_TYPE;
use reqwest::{Client, RequestBuilder};
use serde::{Deserialize, Serialize};

use crate::error::CollectorError;
use crate::spool::{CollectorSpool, SpoolEventRecord};

const DEFAULT_SOURCE_DEVICE: &str = "mac-collector";
const MAX_BACKOFF_SECS: u64 = 30;

/// Configuration for the two-stage HTTP pusher (`Mac collector -> Linux server`).
#[derive(Debug, Clone)]
pub struct PusherConfig {
    pub base_url: String,
    pub account_wxid: String,
    pub bearer_token: Option<String>,
    pub batch_size: usize,
    pub max_retries: u32,
}

/// Summary of a single `drain_once` or retried push pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PushReport {
    pub media_checked: usize,
    pub media_uploaded: usize,
    pub media_deduped: usize,
    pub events_pushed: usize,
    pub events_inserted: usize,
    pub latest_evidence_seq: i64,
}

#[derive(Debug, Serialize)]
struct MediaMissingRequest<'a> {
    account: &'a str,
    sha256s: &'a [String],
}

#[derive(Debug, Deserialize)]
struct MediaMissingResponse {
    missing: Vec<String>,
}

#[derive(Debug, Serialize)]
struct IngestEventsRequest<'a> {
    account: &'a str,
    events: Vec<WireIngestEvent>,
}

#[derive(Debug, Serialize)]
struct WireIngestEvent {
    event_kind: String,
    natural_key: String,
    source_device: String,
    observed_at: i64,
    payload_b64: String,
}

#[derive(Debug, Deserialize)]
struct IngestEventsResponse {
    inserted: usize,
    latest_evidence_seq: i64,
}

/// Compute exponential retry backoff: 1s -> 2s -> 4s -> 8s -> 16s -> 30s (capped at 30s).
pub fn backoff_delay(attempt: u32) -> Duration {
    let secs = 1_u64
        .checked_shl(attempt)
        .unwrap_or(u64::MAX)
        .min(MAX_BACKOFF_SECS);
    Duration::from_secs(secs)
}

/// Reliable two-stage HTTP pusher delivering spooled media and evidence events
/// from a macOS collector to a Linux archive server.
pub struct HttpPusher {
    config: PusherConfig,
    client: Client,
    source_device: String,
}

impl HttpPusher {
    /// Construct a new `HttpPusher` with a default HTTP client.
    pub fn new(config: PusherConfig) -> Result<Self, CollectorError> {
        let client = Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| http_io_error(format!("build http client: {e}")))?;
        Ok(Self::with_client(config, client))
    }

    /// Construct a new `HttpPusher` with a caller-supplied `reqwest::Client`.
    pub fn with_client(config: PusherConfig, client: Client) -> Self {
        Self {
            config,
            client,
            source_device: DEFAULT_SOURCE_DEVICE.to_string(),
        }
    }

    /// Override the fallback `source_device` attached to events whose payload does not
    /// embed a `source_device` field.
    pub fn with_source_device(mut self, source_device: impl Into<String>) -> Self {
        self.source_device = source_device.into();
        self
    }

    pub fn config(&self) -> &PusherConfig {
        &self.config
    }

    /// Execute one reliable push pass over the local spool:
    ///
    /// 1. **Media-before-message**: handshake missing SHA-256 hashes via
    ///    `POST /api/ingest/media/missing`, upload only missing blobs via
    ///    `PUT /api/ingest/media/{sha256}?account=...&ext=...`, and immediately
    ///    `ack_media` for already-present and uploaded blobs.
    /// 2. **Strict serial event push**: peek `spool_seq ASC` batches, send to
    ///    `POST /api/ingest/events`, and call `spool.ack_events(...)` ONLY after
    ///    a `200 OK` server ACK. On any network or 5xx error, the unacked batch
    ///    remains intact in the spool for lossless retry.
    pub async fn drain_once(&self, spool: &mut CollectorSpool) -> Result<PushReport, CollectorError> {
        let mut report = PushReport::default();
        let batch_size = self.config.batch_size.max(1);
        let base_url = self.config.base_url.trim_end_matches('/');

        // Phase 1: Media-before-message with handshake deduplication.
        loop {
            let pending = spool.list_pending_media(batch_size)?;
            if pending.is_empty() {
                break;
            }
            report.media_checked += pending.len();

            let hashes: Vec<String> = pending.iter().map(|m| m.sha256.clone()).collect();
            let missing_hashes = self.query_missing_media(base_url, &hashes).await?;
            let missing_set: HashSet<String> = missing_hashes.into_iter().collect();

            // Immediately ACK media already stored on the server.
            let already_present: Vec<String> = pending
                .iter()
                .filter(|m| !missing_set.contains(&m.sha256))
                .map(|m| m.sha256.clone())
                .collect();
            if !already_present.is_empty() {
                spool.ack_media(&already_present)?;
                report.media_deduped += already_present.len();
            }

            // Upload only missing blobs, ACKing each immediately upon 200 OK.
            for media in &pending {
                if !missing_set.contains(&media.sha256) {
                    continue;
                }
                let bytes = media.read_bytes()?;
                self.upload_media_blob(base_url, &media.sha256, &media.ext, bytes)
                    .await?;
                spool.ack_media(&[media.sha256.clone()])?;
                report.media_uploaded += 1;
            }
        }

        // Phase 2: Strict serial event push (ACK only after 200 OK).
        loop {
            let batch = spool.peek_serial_batch(batch_size)?;
            if batch.is_empty() {
                break;
            }

            let wire_events: Vec<WireIngestEvent> = batch
                .iter()
                .map(|ev| self.to_wire_event(ev))
                .collect();
            let ack = self.push_events_batch(base_url, wire_events).await?;

            let acked_seqs: Vec<i64> = batch.iter().map(|ev| ev.spool_seq).collect();
            let max_seq = *acked_seqs.last().unwrap_or(&0);
            spool.ack_events(max_seq, &acked_seqs)?;

            report.events_pushed += batch.len();
            report.events_inserted += ack.inserted;
            report.latest_evidence_seq = ack.latest_evidence_seq;
        }

        Ok(report)
    }

    /// Run `drain_once` with exponential backoff up to `config.max_retries` attempts.
    pub async fn drain_with_retries(
        &self,
        spool: &mut CollectorSpool,
    ) -> Result<PushReport, CollectorError> {
        let mut attempt = 0_u32;
        loop {
            match self.drain_once(spool).await {
                Ok(report) => return Ok(report),
                Err(err) => {
                    if attempt >= self.config.max_retries {
                        return Err(err);
                    }
                    let delay = backoff_delay(attempt);
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn query_missing_media(
        &self,
        base_url: &str,
        sha256s: &[String],
    ) -> Result<Vec<String>, CollectorError> {
        let url = format!("{base_url}/api/ingest/media/missing");
        let req_body = MediaMissingRequest {
            account: &self.config.account_wxid,
            sha256s,
        };

        let resp = self
            .apply_auth(self.client.post(&url).json(&req_body))
            .send()
            .await
            .map_err(|e| http_io_error(format!("POST {url} failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(http_io_error(format!(
                "POST {url} returned HTTP {status}: {body}"
            )));
        }

        let parsed: MediaMissingResponse = resp
            .json()
            .await
            .map_err(|e| http_io_error(format!("decode response from {url}: {e}")))?;
        Ok(parsed.missing)
    }

    async fn upload_media_blob(
        &self,
        base_url: &str,
        sha256: &str,
        ext: &str,
        bytes: Vec<u8>,
    ) -> Result<(), CollectorError> {
        let url = format!("{base_url}/api/ingest/media/{sha256}");
        let req = self
            .client
            .put(&url)
            .query(&[("account", self.config.account_wxid.as_str()), ("ext", ext)])
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(bytes);

        let resp = self
            .apply_auth(req)
            .send()
            .await
            .map_err(|e| http_io_error(format!("PUT {url} failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(http_io_error(format!(
                "PUT {url} returned HTTP {status}: {body}"
            )));
        }
        Ok(())
    }

    async fn push_events_batch(
        &self,
        base_url: &str,
        events: Vec<WireIngestEvent>,
    ) -> Result<IngestEventsResponse, CollectorError> {
        let url = format!("{base_url}/api/ingest/events");
        let req_body = IngestEventsRequest {
            account: &self.config.account_wxid,
            events,
        };

        let resp = self
            .apply_auth(self.client.post(&url).json(&req_body))
            .send()
            .await
            .map_err(|e| http_io_error(format!("POST {url} failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(http_io_error(format!(
                "POST {url} returned HTTP {status}: {body}"
            )));
        }

        let parsed: IngestEventsResponse = resp
            .json()
            .await
            .map_err(|e| http_io_error(format!("decode response from {url}: {e}")))?;
        Ok(parsed)
    }

    fn apply_auth(&self, req: RequestBuilder) -> RequestBuilder {
        if let Some(ref token) = self.config.bearer_token {
            if !token.is_empty() {
                return req.bearer_auth(token);
            }
        }
        req
    }

    fn to_wire_event(&self, ev: &SpoolEventRecord) -> WireIngestEvent {
        let source_device = extract_source_device(&ev.raw_payload)
            .unwrap_or_else(|| self.source_device.clone());
        WireIngestEvent {
            event_kind: ev.event_kind.as_str().to_string(),
            natural_key: ev.natural_key.clone(),
            source_device,
            observed_at: ev.observed_at,
            payload_b64: BASE64_STANDARD.encode(&ev.raw_payload),
        }
    }
}

fn extract_source_device(payload: &[u8]) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(payload).ok()?;
    val.get("source_device")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn http_io_error(msg: String) -> CollectorError {
    CollectorError::Io(std::io::Error::other(msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spool::{SpoolEventInput, DEFAULT_SPOOL_MAX_BYTES};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use wx_core::EvidenceEventKind;

    #[derive(Default)]
    struct MockServerState {
        known_media: HashSet<String>,
        media_uploads: HashMap<String, usize>,
        media_bytes: HashMap<String, Vec<u8>>,
        events_attempts: usize,
        fail_first_events_call: bool,
        received_events: Vec<serde_json::Value>,
        auth_failures: usize,
        expected_bearer: String,
    }

    async fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 1024];
        let header_end;
        loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }

        let header_str = String::from_utf8_lossy(&buf[..header_end - 4]);
        let mut lines = header_str.lines();
        let req_line = lines.next()?;
        let mut parts = req_line.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();

        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);

        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_len);

        Some((method, target, headers, body))
    }

    async fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    async fn spawn_mock_server(state: Arc<Mutex<MockServerState>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let Some((method, target, headers, body)) = read_http_request(&mut stream).await
                    else {
                        return;
                    };

                    let (status, resp_body) = {
                        let mut st = state.lock().unwrap();
                        let expected_auth = format!("Bearer {}", st.expected_bearer);
                        if headers.get("authorization").map(String::as_str)
                            != Some(expected_auth.as_str())
                        {
                            st.auth_failures += 1;
                            ("401 Unauthorized", r#"{"error":"unauthorized"}"#.to_string())
                        } else if method == "POST" && target == "/api/ingest/media/missing" {
                            let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            let sha_list = req["sha256s"].as_array().unwrap();
                            let missing: Vec<String> = sha_list
                                .iter()
                                .filter_map(|v| v.as_str())
                                .filter(|s| !st.known_media.contains(*s))
                                .map(str::to_owned)
                                .collect();
                            (
                                "200 OK",
                                serde_json::json!({ "missing": missing }).to_string(),
                            )
                        } else if method == "PUT" && target.starts_with("/api/ingest/media/") {
                            let path_part = target.split('?').next().unwrap();
                            let sha = path_part.trim_start_matches("/api/ingest/media/").to_string();
                            st.known_media.insert(sha.clone());
                            *st.media_uploads.entry(sha.clone()).or_insert(0) += 1;
                            st.media_bytes.insert(sha, body);
                            ("200 OK", r#"{"ok":true}"#.to_string())
                        } else if method == "POST" && target == "/api/ingest/events" {
                            st.events_attempts += 1;
                            if st.fail_first_events_call && st.events_attempts == 1 {
                                (
                                    "503 Service Unavailable",
                                    r#"{"error":"transient disconnect"}"#.to_string(),
                                )
                            } else {
                                let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
                                let evs = req["events"].as_array().unwrap();
                                let count = evs.len();
                                for ev in evs {
                                    st.received_events.push(ev.clone());
                                }
                                let latest_seq = st.received_events.len() as i64;
                                (
                                    "200 OK",
                                    serde_json::json!({
                                        "inserted": count,
                                        "latest_evidence_seq": latest_seq,
                                    })
                                    .to_string(),
                                )
                            }
                        } else {
                            ("404 Not Found", r#"{"error":"not found"}"#.to_string())
                        }
                    };

                    write_http_response(&mut stream, status, &resp_body).await;
                });
            }
        });

        format!("http://{addr}")
    }

    #[test]
    fn backoff_delay_scales_exponentially_and_caps_at_30s() {
        assert_eq!(backoff_delay(0), Duration::from_secs(1));
        assert_eq!(backoff_delay(1), Duration::from_secs(2));
        assert_eq!(backoff_delay(2), Duration::from_secs(4));
        assert_eq!(backoff_delay(3), Duration::from_secs(8));
        assert_eq!(backoff_delay(4), Duration::from_secs(16));
        assert_eq!(backoff_delay(5), Duration::from_secs(30));
        assert_eq!(backoff_delay(50), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn pusher_media_handshake_dedup_and_retry_on_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = CollectorSpool::open(dir.path(), DEFAULT_SPOOL_MAX_BYTES).unwrap();

        let already_sha = "1111111111111111111111111111111111111111111111111111111111111111";
        let missing_small_sha = "2222222222222222222222222222222222222222222222222222222222222222";
        let missing_large_sha = "3333333333333333333333333333333333333333333333333333333333333333";

        // Stage two small media files and register one large media pointer.
        assert!(spool
            .stage_small_media(already_sha, "jpg", b"already-on-server-bytes")
            .unwrap());
        assert!(spool
            .stage_small_media(missing_small_sha, "png", b"new-small-image-bytes")
            .unwrap());
        let large_src = dir.path().join("wechat_original_video.mp4");
        std::fs::write(&large_src, b"streamed-large-video-bytes").unwrap();
        spool
            .register_large_media_pointer(missing_large_sha, "mp4", &large_src, 26)
            .unwrap();

        // Enqueue 3 message events.
        let events: Vec<SpoolEventInput> = (1..=3_i64)
            .map(|i| SpoolEventInput {
                event_kind: EvidenceEventKind::WxMsg,
                natural_key: format!("wx:mac-air:message_0.db:wxid_alice:{i}:700{i}:abcd"),
                talker: "wxid_alice".to_string(),
                source_shard: "message_0.db".to_string(),
                source_local_id: i,
                observed_at: 1_700_000_000 + i,
                raw_payload: serde_json::json!({
                    "source_device": "mac-air",
                    "local_id": i,
                    "content": format!("message #{i}"),
                })
                .to_string()
                .into_bytes(),
            })
            .collect();
        assert_eq!(spool.enqueue_events(&events).unwrap(), 3);

        // Configure mock server: `already_sha` is already present; first event push fails with 503.
        let state = Arc::new(Mutex::new(MockServerState {
            known_media: HashSet::from([already_sha.to_string()]),
            fail_first_events_call: true,
            expected_bearer: "super-secret-token".to_string(),
            ..Default::default()
        }));
        let base_url = spawn_mock_server(Arc::clone(&state)).await;

        let client = Client::builder().no_proxy().build().unwrap();
        let pusher = HttpPusher::with_client(
            PusherConfig {
                base_url,
                account_wxid: "wxid_owner".to_string(),
                bearer_token: Some("super-secret-token".to_string()),
                batch_size: 10,
                max_retries: 3,
            },
            client,
        );

        // Attempt #1: media uploads succeed & ACK, but event push hits 503 disconnect.
        let first_res = pusher.drain_once(&mut spool).await;
        assert!(
            first_res.is_err(),
            "first drain_once must fail on simulated 503 disconnect"
        );

        // All 3 message events must remain intact in spool; all 3 media items already ACKed.
        let mid_stats = spool.stats().unwrap();
        assert_eq!(
            mid_stats.pending_events, 3,
            "spool must retain all unacked events after 503"
        );
        assert_eq!(
            mid_stats.pending_media, 0,
            "acked/deduped media must be cleared immediately"
        );
        assert!(large_src.exists(), "large media source file must remain untouched");

        // Attempt #2 (retry after reconnect): succeeds with zero messages lost and zero duplicate media uploads.
        let report = pusher.drain_once(&mut spool).await.unwrap();
        assert_eq!(report.media_checked, 0);
        assert_eq!(report.media_uploaded, 0);
        assert_eq!(report.events_pushed, 3);
        assert_eq!(report.events_inserted, 3);
        assert_eq!(report.latest_evidence_seq, 3);

        let end_stats = spool.stats().unwrap();
        assert_eq!(end_stats.pending_events, 0);
        assert_eq!(end_stats.pending_media, 0);

        let st = state.lock().unwrap();
        assert_eq!(st.auth_failures, 0, "all requests must carry valid Bearer token");
        assert_eq!(
            st.media_uploads.get(already_sha).copied().unwrap_or(0),
            0,
            "server-present media must not be re-uploaded"
        );
        assert_eq!(
            st.media_uploads.get(missing_small_sha).copied().unwrap_or(0),
            1,
            "missing staged media must be uploaded exactly once"
        );
        assert_eq!(
            st.media_uploads.get(missing_large_sha).copied().unwrap_or(0),
            1,
            "missing large media must be streamed and uploaded exactly once"
        );
        assert_eq!(
            st.media_bytes.get(missing_small_sha).map(Vec::as_slice),
            Some(b"new-small-image-bytes".as_slice())
        );
        assert_eq!(
            st.media_bytes.get(missing_large_sha).map(Vec::as_slice),
            Some(b"streamed-large-video-bytes".as_slice())
        );
        assert_eq!(st.received_events.len(), 3, "zero messages lost across retry");
        assert_eq!(st.received_events[0]["source_device"], "mac-air");
        let decoded_0 = BASE64_STANDARD
            .decode(st.received_events[0]["payload_b64"].as_str().unwrap())
            .unwrap();
        let parsed_0: serde_json::Value = serde_json::from_slice(&decoded_0).unwrap();
        assert_eq!(parsed_0["content"], "message #1");
    }
}
