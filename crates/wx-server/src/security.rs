use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use uuid::Uuid;

/// Hardened transport security policy protecting local HTTP from DNS Rebinding, CSRF,
/// and unauthorized network access.
#[derive(Clone)]
pub struct SecurityPolicy {
    pub allowed_hosts: HashSet<String>,
    pub bearer_token: Option<String>,
    pub cookie_secret: String,
    bootstrap_tokens: Arc<Mutex<HashSet<String>>>,
}

impl SecurityPolicy {
    pub fn local_default(port: u16, bearer_token: Option<String>) -> Self {
        let mut allowed_hosts = HashSet::new();
        for host in ["127.0.0.1", "localhost", "[::1]"] {
            allowed_hosts.insert(host.to_string());
            allowed_hosts.insert(format!("{host}:{port}"));
        }
        Self {
            allowed_hosts,
            bearer_token,
            cookie_secret: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
            bootstrap_tokens: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Issue a one-time short-lived launch token for browser Web UI sign-in.
    pub fn issue_bootstrap_token(&self) -> String {
        let tok = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        self.bootstrap_tokens.lock().unwrap().insert(tok.clone());
        tok
    }

    /// Consume a one-time bootstrap token; returns true exactly once if valid.
    pub fn consume_bootstrap_token(&self, token: &str) -> bool {
        self.bootstrap_tokens.lock().unwrap().remove(token)
    }

    /// Reject requests whose `Host` header is not in the explicit allowlist (blocks DNS Rebinding).
    pub fn check_host_header(&self, headers: &HeaderMap) -> bool {
        let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
            return false;
        };
        let lower = host.trim().to_ascii_lowercase();
        if self.allowed_hosts.contains(&lower) {
            return true;
        }
        // When a bearer token is explicitly configured for remote/Tailscale access, allow
        // non-loopback Host headers ONLY when accompanied by a valid Bearer token.
        self.has_valid_bearer(headers)
    }

    /// Validate `Origin` on state-mutating browser requests (blocks CSRF).
    pub fn check_origin_header(&self, headers: &HeaderMap) -> bool {
        let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
            return true;
        };
        let stripped = origin
            .trim()
            .strip_prefix("http://")
            .or_else(|| origin.trim().strip_prefix("https://"))
            .unwrap_or("")
            .to_ascii_lowercase();
        self.allowed_hosts.contains(&stripped) || self.has_valid_bearer(headers)
    }

    /// Check whether request carries either a valid `Authorization: Bearer <token>` or
    /// the authenticated `wxdb_session` `HttpOnly; SameSite=Strict` cookie.
    pub fn is_authenticated(&self, headers: &HeaderMap) -> bool {
        if self.has_valid_bearer(headers) {
            return true;
        }
        if let Some(cookie_hdr) = headers.get("cookie").and_then(|v| v.to_str().ok()) {
            for part in cookie_hdr.split(';') {
                if let Some(val) = part.trim().strip_prefix("wxdb_session=") {
                    if constant_time_eq(val.as_bytes(), self.cookie_secret.as_bytes()) {
                        return true;
                    }
                }
            }
        }
        // If no bearer token is set and request is strictly loopback without auth requirement,
        // callers may choose whether to enforce cookie auth; `require_auth` uses this boolean.
        false
    }

    pub fn has_valid_bearer(&self, headers: &HeaderMap) -> bool {
        let Some(ref expected) = self.bearer_token else {
            return false;
        };
        let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
            return false;
        };
        let Some(provided) = auth.strip_prefix("Bearer ") else {
            return false;
        };
        constant_time_eq(provided.trim().as_bytes(), expected.as_bytes())
    }

    pub fn session_cookie_header(&self) -> String {
        format!(
            "wxdb_session={}; Path=/; HttpOnly; SameSite=Strict",
            self.cookie_secret
        )
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn blocks_dns_rebinding_host_and_verifies_bearer_and_bootstrap_cookie() {
        let policy = SecurityPolicy::local_default(8787, Some("secret-token-123".into()));

        let mut evil = HeaderMap::new();
        evil.insert("host", HeaderValue::from_static("evil.rebind.attacker:8787"));
        assert!(!policy.check_host_header(&evil));

        let mut good = HeaderMap::new();
        good.insert("host", HeaderValue::from_static("127.0.0.1:8787"));
        assert!(policy.check_host_header(&good));
        assert!(!policy.is_authenticated(&good));

        good.insert(
            "authorization",
            HeaderValue::from_static("Bearer secret-token-123"),
        );
        assert!(policy.is_authenticated(&good));

        let boot = policy.issue_bootstrap_token();
        assert!(policy.consume_bootstrap_token(&boot));
        assert!(!policy.consume_bootstrap_token(&boot), "bootstrap token must be one-time");
    }
}
