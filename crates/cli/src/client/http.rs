/*
 * HTTP request plumbing for the Admin API client.
 * Owned by: crates/cli
 */

use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

use super::{get_saved_session, save_session, AdminClient};

pub(super) fn urlencode(s: &str) -> String {
    let mut encoded = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(b as char);
            }
            _ => {
                encoded.push_str(&format!("%{:02X}", b));
            }
        }
    }
    encoded
}

impl AdminClient {
    /// Constructs a new AdminClient instance.
    /// CONTRACT:
    ///  - Precondition: `base_url` is a valid HTTP/HTTPS URL string.
    ///  - Resolves auth token from argument, AXIOM_KEY/AXIOM_TOKEN env, or saved session.
    ///  - Returns initialized `AdminClient`.
    ///  - Idempotent: Yes.
    pub fn new(base_url: &str, auth_key: Option<String>) -> Self {
        let resolved_key = auth_key
            .or_else(|| std::env::var("AXIOM_KEY").ok())
            .or_else(|| std::env::var("AXIOM_TOKEN").ok())
            .or_else(get_saved_session);

        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_default();

        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            auth_key: resolved_key,
            client,
        }
    }

    /// Accessor for resolved authentication key or session token.
    pub fn auth_key(&self) -> Option<&str> {
        self.auth_key.as_deref()
    }

    /// Automatically mints or acquires a local administrator session token from the local SQLite store.
    pub async fn resolve_local_auth_token() -> Option<String> {
        let cfg = axiom_core::ConfigManager::get();
        if axiom_metadata::MetadataStore::init(&cfg.metadata.url, &cfg.metadata.token)
            .await
            .is_ok()
        {
            if let Ok(token) =
                axiom_metadata::MetadataStore::create_session("cli_root", 86400 * 30).await
            {
                let _ = save_session(&token);
                return Some(token);
            }
        }
        None
    }

    /// Sends an HTTP request and parses the JSON response envelope.
    pub(crate) async fn request(
        &self,
        method: reqwest::Method,
        endpoint: &str,
        body: Option<Value>,
    ) -> Result<Value, String> {
        let is_local = self.base_url.contains("127.0.0.1")
            || self.base_url.contains("localhost")
            || self.base_url.contains("::1");

        let mut current_token = self.auth_key.clone();
        if current_token.is_none() && is_local {
            current_token = Self::resolve_local_auth_token().await;
        }

        let url = format!("{}{}", self.base_url, endpoint);
        let mut req = self.client.request(method.clone(), &url);

        if let Some(ref key) = current_token {
            req = req.header("X-Axiom-Key", key);
            req = req.header("Authorization", format!("Bearer {}", key));
        }

        if let Some(ref b) = body {
            req = req.json(b);
        }

        let res = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                if e.is_connect() {
                    return Err(format!(
                        "Cannot connect to Axiom daemon at '{}'.\n  -> Is the server running? Start it with: axiom server\n  -> Or specify a custom target URL with: axiom --url <URL>",
                        self.base_url
                    ));
                }
                return Err(format!("Network request to '{}' failed: {}", url, e));
            }
        };

        let mut status = res.status();
        let mut json_resp: Value = res
            .json()
            .await
            .unwrap_or(json!({ "error": { "message": "Failed to parse JSON response" } }));

        // If local session expired or was rejected, auto-regenerate local admin session and retry once
        if status == reqwest::StatusCode::UNAUTHORIZED && is_local {
            if let Some(fresh_token) = Self::resolve_local_auth_token().await {
                let mut retry_req = self.client.request(method, &url);
                retry_req = retry_req.header("X-Axiom-Key", &fresh_token);
                retry_req = retry_req.header("Authorization", format!("Bearer {}", fresh_token));
                if let Some(ref b) = body {
                    retry_req = retry_req.json(b);
                }
                if let Ok(retry_res) = retry_req.send().await {
                    status = retry_res.status();
                    if let Ok(val) = retry_res.json::<Value>().await {
                        json_resp = val;
                    }
                }
            }
        }

        if !status.is_success() {
            let error_msg = json_resp
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("Unknown server error");

            if status == reqwest::StatusCode::UNAUTHORIZED {
                return Err(format!(
                    "Authentication required (HTTP 401 Unauthorized): {}\n  -> Supply an API key using '--api-key <KEY>' or set the AXIOM_KEY environment variable",
                    error_msg
                ));
            }

            if status == reqwest::StatusCode::FORBIDDEN {
                return Err(format!(
                    "Access forbidden (HTTP 403 Forbidden): {}\n  -> Ensure your API key or role has sufficient RBAC permissions",
                    error_msg
                ));
            }

            return Err(format!(
                "Server returned HTTP {} ({}): {}",
                status.as_u16(),
                status.canonical_reason().unwrap_or(""),
                error_msg
            ));
        }

        Ok(json_resp)
    }
}
