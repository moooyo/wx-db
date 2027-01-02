//! Bearer/cookie Web API authentication, signed expiring session cookies, CSRF origin validation,
//! least-privilege sync token isolation, and bounded per-client IP rate limiting.
use std::{
    collections::hash_map::RandomState,
    hash::BuildHasher,
    net::IpAddr,
    str::FromStr,
    sync::atomic::AtomicU64,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{request::Parts, uri::Authority, Method, Uri},
};

use super::*;

const AUTH_RATE_WINDOW: Duration = Duration::from_secs(60);
const AUTH_MAX_FAILURES: usize = 10;
const AUTH_RATE_MAX_CLIENTS: usize = 4096;
const SESSION_TTL_SECS: u64 = 7 * 24 * 3600;
const MAX_REVOKED_SESSIONS: usize = 4096;
const SESSION_TOKEN_VERSION: &str = "v1";

static SESSION_NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Fixed-length constant-time comparison via SHA-256 digests so token length is not leaked by timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let da = Sha256::digest(a);
    let db = Sha256::digest(b);
    let mut diff = 0u8;
    for (&x, &y) in da.iter().zip(db.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// RFC 2104 HMAC-SHA256 using the workspace's existing `sha2` crate.
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k0 = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        k0[..32].copy_from_slice(&digest);
    } else {
        k0[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k0[i];
        opad[i] ^= k0[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// Generate a per-process 256-bit secret key for signing session cookies.
pub(super) fn generate_session_key() -> [u8; 32] {
    #[cfg(unix)]
    {
        use std::io::Read as _;
        if let Ok(mut f) = File::open("/dev/urandom") {
            let mut key = [0u8; 32];
            if f.read_exact(&mut key).is_ok() {
                return key;
            }
        }
    }

    // Mix independent OS-CSPRNG-seeded per-thread RandomState outputs with process/time entropy.
    let mut hasher = Sha256::new();
    hasher.update(b"wx-db-session-key-v1");
    hasher.update(std::process::id().to_le_bytes());
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(now_nanos.to_le_bytes());
    hasher.update(
        SESSION_NONCE_COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .to_le_bytes(),
    );

    let mix_state = |h: &mut Sha256, tag: u64| {
        let rs = RandomState::new();
        h.update(rs.hash_one(tag).to_le_bytes());
        h.update(rs.hash_one(tag ^ 0x9e37_79b9_7f4a_7c15).to_le_bytes());
    };
    mix_state(&mut hasher, 0);

    // Each fresh OS thread initializes its thread-local RandomState from the OS CSPRNG.
    let mut handles = Vec::with_capacity(2);
    for t in 1u64..=2 {
        handles.push(std::thread::spawn(move || {
            let rs = RandomState::new();
            (
                rs.hash_one(t),
                rs.hash_one(t ^ 0xbf58_476d_1ce4_e5b9),
            )
        }));
    }
    for h in handles {
        if let Ok((a, b)) = h.join() {
            hasher.update(a.to_le_bytes());
            hasher.update(b.to_le_bytes());
        }
    }
    hasher.finalize().into()
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn derive_session_signing_key(session_key: &[u8; 32], api_token: &str) -> [u8; 32] {
    hmac_sha256(session_key, api_token.as_bytes())
}

fn mint_session_token_at(session_key: &[u8; 32], api_token: &str, now_unix: u64) -> String {
    let exp_unix = now_unix.saturating_add(SESSION_TTL_SECS);
    let seq = SESSION_NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut nonce_input = Vec::with_capacity(32);
    nonce_input.extend_from_slice(b"sid:");
    nonce_input.extend_from_slice(&seq.to_le_bytes());
    nonce_input.extend_from_slice(&nanos.to_le_bytes());
    let nonce_digest = hmac_sha256(session_key, &nonce_input);
    let nonce_hex = hex::encode(&nonce_digest[..16]);

    let payload = format!("{SESSION_TOKEN_VERSION}.{exp_unix}.{nonce_hex}");
    let signing_key = derive_session_signing_key(session_key, api_token);
    let sig_hex = hex::encode(hmac_sha256(&signing_key, payload.as_bytes()));
    format!("{payload}.{sig_hex}")
}

/// Verify format, expiry, and HMAC-SHA256 signature of a signed session cookie.
/// Returns `Some((nonce_hex, exp_unix))` when cryptographically valid and unexpired.
fn verify_session_token_at<'a>(
    session_key: &[u8; 32],
    api_token: &str,
    token: &'a str,
    now_unix: u64,
) -> Option<(&'a str, u64)> {
    let mut parts = token.split('.');
    let version = parts.next()?;
    let exp_str = parts.next()?;
    let nonce_hex = parts.next()?;
    let sig_hex = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if version != SESSION_TOKEN_VERSION {
        return None;
    }
    let exp_unix: u64 = exp_str.parse().ok()?;
    if exp_unix <= now_unix {
        return None;
    }
    if nonce_hex.len() != 32 || !nonce_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if sig_hex.len() != 64 || !sig_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let payload = format!("{version}.{exp_unix}.{nonce_hex}");
    let signing_key = derive_session_signing_key(session_key, api_token);
    let expected_sig = hex::encode(hmac_sha256(&signing_key, payload.as_bytes()));
    if !constant_time_eq(expected_sig.as_bytes(), sig_hex.as_bytes()) {
        return None;
    }
    Some((nonce_hex, exp_unix))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthOutcome {
    Allowed,
    Rejected,
    RateLimited,
}

/// Bounded per-client IP failure rate limiter preventing both cross-client lockout DoS and
/// spoofed-IP memory exhaustion.
pub(super) struct AuthRateLimiter {
    clients: HashMap<String, VecDeque<Instant>>,
}

impl AuthRateLimiter {
    pub(super) fn new() -> Self {
        Self {
            clients: HashMap::new(),
        }
    }

    fn prune_queue(q: &mut VecDeque<Instant>, now: Instant) {
        while q
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > AUTH_RATE_WINDOW)
        {
            q.pop_front();
        }
    }

    fn evict_if_full(&mut self, now: Instant) {
        if self.clients.len() < AUTH_RATE_MAX_CLIENTS {
            return;
        }
        self.clients.retain(|_, q| {
            Self::prune_queue(q, now);
            !q.is_empty()
        });
        if self.clients.len() >= AUTH_RATE_MAX_CLIENTS {
            if let Some(oldest_key) = self
                .clients
                .iter()
                .min_by_key(|(_, q)| q.back().copied())
                .map(|(k, _)| k.clone())
            {
                self.clients.remove(&oldest_key);
            }
        }
    }

    /// Atomically enforce the failure threshold, evaluate `verify`, and record the outcome
    /// without releasing the lock across the check-verify-record window.
    pub(super) fn check_and_record<F>(&mut self, client_key: &str, verify: F) -> AuthOutcome
    where
        F: FnOnce() -> bool,
    {
        let now = Instant::now();
        if let Some(q) = self.clients.get_mut(client_key) {
            Self::prune_queue(q, now);
            if q.len() >= AUTH_MAX_FAILURES {
                return AuthOutcome::RateLimited;
            }
            if q.is_empty() {
                self.clients.remove(client_key);
            }
        }

        if verify() {
            self.clients.remove(client_key);
            AuthOutcome::Allowed
        } else {
            if !self.clients.contains_key(client_key) {
                self.evict_if_full(now);
            }
            let q = self.clients.entry(client_key.to_string()).or_default();
            Self::prune_queue(q, now);
            q.push_back(now);
            AuthOutcome::Rejected
        }
    }
}

impl WebState {
    pub(super) fn mint_session_token(&self, api_token: &str) -> String {
        mint_session_token_at(&self.session_key, api_token, now_unix_secs())
    }

    pub(super) fn verify_session_cookie(
        &self,
        api_token: &str,
        cookie_val: &str,
    ) -> Option<(String, u64)> {
        let now = now_unix_secs();
        let (nonce, exp) = verify_session_token_at(&self.session_key, api_token, cookie_val, now)?;
        let mut revoked = self
            .revoked_sessions
            .lock()
            .expect("revoked_sessions lock");
        if revoked.contains_key(nonce) {
            revoked.retain(|_, e| *e > now);
            return None;
        }
        Some((nonce.to_string(), exp))
    }

    pub(super) fn revoke_session(&self, nonce: String, exp_unix: u64) {
        let now = now_unix_secs();
        if exp_unix <= now {
            return;
        }
        let mut revoked = self
            .revoked_sessions
            .lock()
            .expect("revoked_sessions lock");
        revoked.retain(|_, e| *e > now);
        if revoked.len() >= MAX_REVOKED_SESSIONS {
            if let Some(earliest_key) = revoked
                .iter()
                .min_by_key(|(_, e)| **e)
                .map(|(k, _)| k.clone())
            {
                revoked.remove(&earliest_key);
            }
        }
        revoked.insert(nonce, exp_unix);
    }

    fn check_and_record_auth<F>(&self, client_key: &str, verify: F) -> AuthOutcome
    where
        F: FnOnce() -> bool,
    {
        self.auth_rate_limiter
            .lock()
            .expect("auth_rate_limiter lock")
            .check_and_record(client_key, verify)
    }

    fn verify_web_credential(&self, expected_api_token: &str, cred: WebCredential<'_>) -> bool {
        match cred {
            WebCredential::ApiHeader(tok) => {
                constant_time_eq(expected_api_token.as_bytes(), tok.as_bytes())
            }
            WebCredential::SessionCookie(cookie_val) => self
                .verify_session_cookie(expected_api_token, cookie_val)
                .is_some(),
            WebCredential::DisallowedHeader => false,
        }
    }
}

/// Optional client rate-limit key extractor backed by `ConnectInfo<SocketAddr>` when present.
pub(super) struct ClientKey(pub(super) String);

impl<S: Send + Sync> FromRequestParts<S> for ClientKey {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0);
        Ok(Self(extract_client_key(peer, &parts.headers)))
    }
}

/// Derive a per-client rate-limit bucket key from the TCP peer IP.
/// Untrusted `X-Forwarded-For` / `X-Real-IP` headers are ignored unless the direct TCP peer is
/// loopback (a trusted local reverse proxy), where the rightmost valid IP is used to prevent
/// client-side header spoofing. Falls back cleanly to `"local"` when `ConnectInfo` is absent.
fn extract_client_key(peer: Option<SocketAddr>, headers: &HeaderMap) -> String {
    let Some(addr) = peer else {
        return "local".to_string();
    };
    if addr.ip().is_loopback() {
        if let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| {
                raw.rsplit(',')
                    .map(str::trim)
                    .find(|s| !s.is_empty())
                    .and_then(|s| s.parse::<IpAddr>().ok())
            })
        {
            return ip.to_string();
        }
        if let Some(ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<IpAddr>().ok())
        {
            return ip.to_string();
        }
    }
    addr.ip().to_string()
}

/// Detect whether the external client connection arrived over HTTPS via `X-Forwarded-Proto`
/// or RFC 7239 `Forwarded` (handling comma-separated multi-hop headers and quoted values).
fn is_https_request(headers: &HeaderMap) -> bool {
    if headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .next()
                .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
        })
    {
        return true;
    }
    headers
        .get(header::FORWARDED)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|first_hop| {
            first_hop.split(';').any(|param| {
                let Some((k, raw_v)) = param.split_once('=') else {
                    return false;
                };
                let val = raw_v.trim().trim_matches('"');
                k.trim().eq_ignore_ascii_case("proto") && val.eq_ignore_ascii_case("https")
            })
        })
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let auth = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = auth.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let tok = rest.trim();
    (!tok.is_empty()).then_some(tok)
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<&str> {
    for hdr in headers.get_all(header::COOKIE) {
        let Ok(cookie_hdr) = hdr.to_str() else {
            continue;
        };
        for part in cookie_hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == "wx_db_token" {
                    let v = v.trim();
                    if !v.is_empty() {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy)]
enum WebCredential<'a> {
    ApiHeader(&'a str),
    SessionCookie(&'a str),
    /// Request supplied a non-empty sync-only header (`X-Sync-Token`) against a Web UI route.
    DisallowedHeader,
}

fn extract_web_credential(headers: &HeaderMap) -> Option<WebCredential<'_>> {
    if let Some(tok) = extract_bearer_token(headers) {
        return Some(WebCredential::ApiHeader(tok));
    }
    if let Some(tok) = headers.get("x-api-token").and_then(|v| v.to_str().ok()) {
        let tok = tok.trim();
        if !tok.is_empty() {
            return Some(WebCredential::ApiHeader(tok));
        }
    }
    if let Some(cookie) = extract_session_cookie(headers) {
        return Some(WebCredential::SessionCookie(cookie));
    }
    if let Some(tok) = headers.get("x-sync-token").and_then(|v| v.to_str().ok()) {
        if !tok.trim().is_empty() {
            return Some(WebCredential::DisallowedHeader);
        }
    }
    None
}

fn extract_sync_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(tok) = extract_bearer_token(headers) {
        return Some(tok);
    }
    if let Some(tok) = headers.get("x-sync-token").and_then(|v| v.to_str().ok()) {
        let tok = tok.trim();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    None
}

fn has_explicit_api_auth_header(headers: &HeaderMap) -> bool {
    if extract_bearer_token(headers).is_some() {
        return true;
    }
    if headers
        .get("x-api-token")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    if headers
        .get("x-sync-token")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    false
}

fn is_state_changing_method(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

fn parse_authority_host_port(raw: &str) -> Option<(String, Option<u16>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('@') {
        return None;
    }
    let auth = Authority::from_str(trimmed).ok()?;
    Some((auth.host().to_string(), auth.port_u16()))
}

fn collect_target_authorities(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    uri: &Uri,
) -> Vec<(String, Option<u16>)> {
    let mut targets = Vec::new();
    let mut host_is_loopback = false;
    if let Some(raw_host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        if let Some((h, p)) = parse_authority_host_port(raw_host) {
            host_is_loopback = h.eq_ignore_ascii_case("localhost")
                || h == "127.0.0.1"
                || h == "[::1]"
                || h == "::1";
            targets.push((h, p));
        }
    } else if let Some(auth) = uri.authority() {
        let h = auth.host().to_string();
        host_is_loopback = h.eq_ignore_ascii_case("localhost")
            || h == "127.0.0.1"
            || h == "[::1]"
            || h == "::1";
        targets.push((h, auth.port_u16()));
    }

    // Behind a local reverse proxy that does not preserve `Host`, allow matching `X-Forwarded-Host`.
    if host_is_loopback && peer.is_some_and(|p| p.ip().is_loopback()) {
        if let Some(xfh) = headers
            .get("x-forwarded-host")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
        {
            if let Some(hp) = parse_authority_host_port(xfh) {
                targets.push(hp);
            }
        }
    }
    targets
}

fn url_matches_any_target(
    raw_url: &str,
    targets: &[(String, Option<u16>)],
    is_https: bool,
) -> bool {
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return false;
    };
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return false;
    }
    if is_https && scheme != "https" {
        return false;
    }
    let Some(origin_host) = parsed.host_str() else {
        return false;
    };
    let Some(origin_eff_port) = parsed.port_or_known_default() else {
        return false;
    };
    let default_target_port = if is_https { 443 } else { 80 };

    targets.iter().any(|(target_host, target_port)| {
        if !origin_host.eq_ignore_ascii_case(target_host) {
            return false;
        }
        match target_port {
            Some(tp) => origin_eff_port == *tp,
            None => parsed.port().is_none() || origin_eff_port == default_target_port,
        }
    })
}

/// Validate browser CSRF defenses (`Sec-Fetch-Site`, `Origin`, `Referer`) on state-changing
/// requests that do not carry an explicit non-cookie API/sync auth header.
fn validate_csrf(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    uri: &Uri,
) -> std::result::Result<(), &'static str> {
    for raw_sfs in headers.get_all("sec-fetch-site") {
        let sfs = raw_sfs
            .to_str()
            .map_err(|_| "invalid Sec-Fetch-Site header")?
            .trim();
        if !sfs.eq_ignore_ascii_case("same-origin") && !sfs.eq_ignore_ascii_case("none") {
            return Err("cross-origin request blocked by Sec-Fetch-Site");
        }
    }

    let has_origin = headers.contains_key(header::ORIGIN);
    let has_referer = headers.contains_key(header::REFERER);
    if !has_origin && !has_referer {
        return Ok(());
    }

    let targets = collect_target_authorities(peer, headers, uri);
    if targets.is_empty() {
        return Err("missing Host header for Origin/Referer verification");
    }
    let is_https = is_https_request(headers);

    for raw_origin in headers.get_all(header::ORIGIN) {
        let origin = raw_origin
            .to_str()
            .map_err(|_| "invalid Origin header")?
            .trim();
        if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
            return Err("cross-origin request blocked: null Origin");
        }
        if !url_matches_any_target(origin, &targets, is_https) {
            return Err("cross-origin request blocked: Origin mismatch");
        }
    }

    for raw_referer in headers.get_all(header::REFERER) {
        let referer = raw_referer
            .to_str()
            .map_err(|_| "invalid Referer header")?
            .trim();
        if referer.is_empty() || !url_matches_any_target(referer, &targets, is_https) {
            return Err("cross-origin request blocked: Referer mismatch");
        }
    }

    Ok(())
}

fn rate_limited_response() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, HeaderValue::from_static("60"))],
        "too many failed authentication attempts",
    )
        .into_response()
}

pub(super) async fn auth_middleware(
    State(st): State<Arc<WebState>>,
    req: Request,
    next: Next,
) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);

    // Enforce browser CSRF checks on all state-changing requests not authenticated via an
    // explicit non-cookie API/sync header (covers both cookie-authenticated and `--no-auth` mode).
    if is_state_changing_method(req.method()) && !has_explicit_api_auth_header(req.headers()) {
        if let Err(reason) = validate_csrf(peer, req.headers(), req.uri()) {
            return (StatusCode::FORBIDDEN, reason).into_response();
        }
    }

    if st.no_auth {
        return next.run(req).await;
    }

    let path = req.uri().path();
    let client_key = extract_client_key(peer, req.headers());

    // Least-privilege isolation: `/api/sync/*` ONLY accepts `WX_DB_SYNC_TOKEN` (never browser
    // cookies or `WX_DB_API_TOKEN`), and fails closed with 503 if `WX_DB_SYNC_TOKEN` is unset.
    if path.starts_with("/api/sync/") {
        let Some(expected_sync) = st.sync_token.as_deref() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "sync API disabled: set WX_DB_SYNC_TOKEN",
            )
                .into_response();
        };
        if let Some(provided) = extract_sync_token(req.headers()) {
            match st.check_and_record_auth(&client_key, || {
                constant_time_eq(expected_sync.as_bytes(), provided.as_bytes())
            }) {
                AuthOutcome::Allowed => return next.run(req).await,
                AuthOutcome::RateLimited => return rate_limited_response(),
                AuthOutcome::Rejected => {}
            }
        }
        return (
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"wx-db-sync\""),
            )],
            "unauthorized",
        )
            .into_response();
    }

    let Some(expected) = st.api_token.as_deref() else {
        return next.run(req).await;
    };
    let is_protected = path.starts_with("/api/") || path.starts_with("/blob/");
    if !is_protected
        || path == "/api/auth/status"
        || path == "/api/auth/login"
        || path == "/api/auth/logout"
    {
        return next.run(req).await;
    }
    if let Some(cred) = extract_web_credential(req.headers()) {
        match st.check_and_record_auth(&client_key, || st.verify_web_credential(expected, cred)) {
            AuthOutcome::Allowed => return next.run(req).await,
            AuthOutcome::RateLimited => return rate_limited_response(),
            AuthOutcome::Rejected => {}
        }
    }
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"wx-db\""),
        )],
        "unauthorized",
    )
        .into_response()
}

pub(super) async fn api_auth_status(
    State(st): State<Arc<WebState>>,
    ClientKey(client_key): ClientKey,
    headers: HeaderMap,
) -> Response {
    let Some(expected) = st.api_token.as_deref() else {
        return Json(serde_json::json!({ "authenticated": true, "auth_enabled": false }))
            .into_response();
    };
    let Some(cred) = extract_web_credential(&headers) else {
        return Json(serde_json::json!({
            "authenticated": false,
            "auth_enabled": true,
        }))
        .into_response();
    };
    let authenticated =
        match st.check_and_record_auth(&client_key, || st.verify_web_credential(expected, cred)) {
            AuthOutcome::Allowed => true,
            AuthOutcome::Rejected => false,
            AuthOutcome::RateLimited => return rate_limited_response(),
        };
    Json(serde_json::json!({
        "authenticated": authenticated,
        "auth_enabled": true,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub(super) struct LoginBody {
    token: String,
}

pub(super) async fn api_auth_login(
    State(st): State<Arc<WebState>>,
    ClientKey(client_key): ClientKey,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let Some(expected) = st.api_token.as_deref() else {
        return Json(serde_json::json!({ "ok": true, "auth_enabled": false })).into_response();
    };
    match st.check_and_record_auth(&client_key, || {
        constant_time_eq(expected.as_bytes(), body.token.trim().as_bytes())
    }) {
        AuthOutcome::RateLimited => return rate_limited_response(),
        AuthOutcome::Rejected => return (StatusCode::UNAUTHORIZED, "invalid token").into_response(),
        AuthOutcome::Allowed => {}
    }

    let session_token = st.mint_session_token(expected);
    let secure_attr = if is_https_request(&headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "wx_db_token={session_token}; Path=/; HttpOnly; SameSite=Strict{secure_attr}; Max-Age={SESSION_TTL_SECS}"
    );
    let Ok(val) = HeaderValue::from_str(&cookie) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to construct session cookie",
        )
            .into_response();
    };
    let mut resp = Json(serde_json::json!({ "ok": true, "auth_enabled": true })).into_response();
    resp.headers_mut().insert(header::SET_COOKIE, val);
    resp
}

pub(super) async fn api_auth_logout(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
) -> Response {
    if let (Some(expected), Some(cookie_val)) = (
        st.api_token.as_deref(),
        extract_session_cookie(&headers),
    ) {
        if let Some((nonce, exp)) = st.verify_session_cookie(expected, cookie_val) {
            st.revoke_session(nonce, exp);
        }
    }

    let is_https = is_https_request(&headers);
    let secure_attr = if is_https { "; Secure" } else { "" };
    let cookie =
        format!("wx_db_token=; Path=/; HttpOnly; SameSite=Strict{secure_attr}; Max-Age=0");
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    if is_https {
        resp.headers_mut().insert(
            header::HeaderName::from_static("clear-site-data"),
            HeaderValue::from_static("\"cache\", \"storage\""),
        );
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc4231_test_vector() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex::encode(mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Key longer than 64-byte SHA-256 block size (RFC 4231 Test Case 6).
        let long_key = [0xaau8; 131];
        let mac6 = hmac_sha256(
            &long_key,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            hex::encode(mac6),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn session_token_signs_expires_and_rejects_raw_or_tampered_values() {
        let key = [0x42u8; 32];
        let master = "master-secret;with=special";
        let now = 1_750_000_000u64;
        let tok = mint_session_token_at(&key, master, now);
        assert!(!tok.contains(master));
        assert!(tok.starts_with("v1."));

        // Valid before expiry.
        assert!(verify_session_token_at(&key, master, &tok, now + 10).is_some());
        // Expired at/after expiry.
        assert!(verify_session_token_at(&key, master, &tok, now + SESSION_TTL_SECS).is_none());
        // Raw master token is rejected as a session cookie.
        assert!(verify_session_token_at(&key, master, master, now + 10).is_none());
        // Different API token or server key invalidates the signature.
        assert!(verify_session_token_at(&key, "other-master", &tok, now + 10).is_none());
        let other_key = [0x99u8; 32];
        assert!(verify_session_token_at(&other_key, master, &tok, now + 10).is_none());
    }

    #[test]
    fn is_https_request_handles_multi_hop_and_quoted_forwarded_headers() {
        let mut h1 = HeaderMap::new();
        h1.insert(
            header::FORWARDED,
            HeaderValue::from_static("for=1.2.3.4;proto=https, for=5.6.7.8;proto=http"),
        );
        assert!(is_https_request(&h1));

        let mut h2 = HeaderMap::new();
        h2.insert(
            header::FORWARDED,
            HeaderValue::from_static("for=1.2.3.4;proto=\"https\""),
        );
        assert!(is_https_request(&h2));

        let mut h3 = HeaderMap::new();
        h3.insert(
            header::FORWARDED,
            HeaderValue::from_static("for=1.2.3.4;proto=http, for=5.6.7.8;proto=https"),
        );
        assert!(!is_https_request(&h3));
    }

    #[test]
    fn rate_limiter_isolates_clients_and_caps_table_size() {
        let mut rl = AuthRateLimiter::new();
        for _ in 0..AUTH_MAX_FAILURES {
            assert_eq!(rl.check_and_record("198.51.100.1", || false), AuthOutcome::Rejected);
        }
        assert_eq!(
            rl.check_and_record("198.51.100.1", || true),
            AuthOutcome::RateLimited
        );
        // Different client IP is unaffected.
        assert_eq!(
            rl.check_and_record("198.51.100.2", || true),
            AuthOutcome::Allowed
        );
        // Bounded table cap prevents memory exhaustion under IP spoofing.
        for i in 0..(AUTH_RATE_MAX_CLIENTS + 64) {
            let ip = format!("10.0.{}.{}", (i / 256) % 256, i % 256);
            let _ = rl.check_and_record(&ip, || false);
        }
        assert!(rl.clients.len() <= AUTH_RATE_MAX_CLIENTS);
    }

    #[test]
    fn extract_client_key_ignores_spoofed_xff_from_non_loopback_peers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 203.0.113.99"),
        );
        let remote: SocketAddr = "198.51.100.7:54321".parse().unwrap();
        assert_eq!(extract_client_key(Some(remote), &headers), "198.51.100.7");

        let loopback: SocketAddr = "127.0.0.1:54321".parse().unwrap();
        assert_eq!(
            extract_client_key(Some(loopback), &headers),
            "203.0.113.99"
        );
        assert_eq!(extract_client_key(None, &headers), "local");
    }

    #[test]
    fn validate_csrf_checks_sec_fetch_site_origin_and_referer() {
        let uri: Uri = "/api/admin/maintenance/verify".parse().unwrap();

        // Non-browser client without Origin/Referer/Sec-Fetch-Site passes.
        let mut plain = HeaderMap::new();
        plain.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        assert!(validate_csrf(None, &plain, &uri).is_ok());

        // Same-origin browser request passes.
        let mut same = HeaderMap::new();
        same.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        same.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8787"),
        );
        same.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(validate_csrf(None, &same, &uri).is_ok());

        // Same-site different port fails (both Origin port mismatch and Sec-Fetch-Site: same-site).
        let mut diff_port = HeaderMap::new();
        diff_port.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        diff_port.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9999"),
        );
        assert!(validate_csrf(None, &diff_port, &uri).is_err());

        let mut same_site = HeaderMap::new();
        same_site.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        same_site.insert("sec-fetch-site", HeaderValue::from_static("same-site"));
        assert!(validate_csrf(None, &same_site, &uri).is_err());

        // Cross-origin Referer fails.
        let mut bad_ref = HeaderMap::new();
        bad_ref.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
        bad_ref.insert(
            header::REFERER,
            HeaderValue::from_static("http://evil.example/attack"),
        );
        assert!(validate_csrf(None, &bad_ref, &uri).is_err());
    }
}
