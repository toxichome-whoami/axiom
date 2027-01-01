/*
 * API key authentication and identity resolution middleware.
 * Owned by: crates/security (auth)
 * Key deps: axum, axiom_core, axiom_metadata, axiom_blob, axiom_cache, axiom_metrics
 * Invariants: Capability tickets verified before session cookies; request carries AuthContext on success.
 */

use crate::auth::api_key::validate_api_key_with_client_ip;
use crate::auth::session::resolve_session_context;
use crate::bans::ban_list::BanList;
use axiom_core::AuthContext;
use axiom_core::AxiomError;
use axiom_core::ConfigManager;
use axum::{extract::Request, middleware::Next, response::Response};

/// Authenticates the request via X-Axiom-Key, X-Api-Key, Bearer Authorization, or session cookie.
/// CONTRACT:
///  - Precondition: Upstream IP rate-limit and ban checks have already completed.
///  - Injects `AuthContext` into request extensions upon successful verification.
///  - Throws `AxiomError(UNAUTHORIZED, 401)` on missing/invalid credentials,
///    or `AxiomError(AUTH_INVALID_KEY, 403)` if key identity is suspended.
///  - Side effects: Updates failure/success counters in BanList.
///  - Idempotent: Yes on success; increments failure bucket on invalid credentials.
pub async fn auth_middleware(mut req: Request, next: Next) -> Result<Response, AxiomError> {
    let config = req
        .extensions()
        .get::<std::sync::Arc<axiom_core::AxiomConfig>>()
        .cloned()
        .unwrap_or_else(ConfigManager::get);

    // Extract raw token from header (prefer dedicated Axiom headers over generic Bearer)
    let mut raw_token_opt = None;

    if let Some(key) = req
        .headers()
        .get("X-Axiom-Key")
        .or_else(|| req.headers().get("X-Api-Key"))
    {
        if let Ok(key_str) = key.to_str() {
            raw_token_opt = Some(key_str);
        }
    }

    if raw_token_opt.is_none() {
        if let Some(auth_hdr) = req
            .headers()
            .get("Authorization")
            .and_then(|h| h.to_str().ok())
        {
            if let Some(stripped) = auth_hdr.strip_prefix("Bearer ") {
                raw_token_opt = Some(stripped);
            }
        }
    }

    if let Some(raw_token) = raw_token_opt {
        let client_ip = crate::rate_limit::resolve_client_ip(&req, &config);
        match validate_api_key_with_client_ip(raw_token, &config, Some(&client_ip)) {
            Ok(ctx) => {
                BanList::record_successful_auth_for_ip(&client_ip, &ctx.api_key_name);
                req.extensions_mut().insert(ctx);
                return Ok(next.run(req).await);
            }
            Err(Some(ban_reason)) => {
                axiom_metrics::MetricsEngine::record_auth_failure("key_suspended");
                return Err(AxiomError::new(
                    "AUTH_INVALID_KEY",
                    &format!("API key is suspended: {}", ban_reason),
                    axum::http::StatusCode::FORBIDDEN,
                ));
            }
            Err(None) => {
                // Not a valid API key token; fall through to test administrative session
            }
        }
    }

    // Check for explicit Capability Ticket invocation on native blob endpoints (/api/v1/blobs/*).
    // MUST execute before session check: capability URLs carrying ticket_sig MUST be validated against
    // the capability ticket registry and signature, and CANNOT bypass ticket revocation/deletion via ambient session cookies.
    let path = req.uri().path();
    let stripped_blob_path = path
        .strip_prefix("/api/v1/blobs/")
        .or_else(|| path.strip_prefix("/blobs/"));

    let has_ticket_sig = stripped_blob_path.is_some()
        && req
            .uri()
            .query()
            .map(|q| q.contains("ticket_sig="))
            .unwrap_or(false);

    if let (Some(raw_stripped), true) = (stripped_blob_path, has_ticket_sig) {
        let stripped = raw_stripped
            .strip_prefix("objects/")
            .or_else(|| raw_stripped.strip_prefix("public/"))
            .unwrap_or(raw_stripped);
        let query = req.uri().query().unwrap_or("");
        let mut ticket_sig: Option<String> = None;
        let mut ticket_exp_str: Option<String> = None;
        let mut has_version_id = false;
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                let decoded_k = urlencoding::decode(k)
                    .unwrap_or(std::borrow::Cow::Borrowed(k))
                    .into_owned();
                if decoded_k == "ticket_sig" {
                    ticket_sig = Some(
                        urlencoding::decode(v)
                            .unwrap_or(std::borrow::Cow::Borrowed(v))
                            .into_owned(),
                    );
                } else if decoded_k == "ticket_exp" {
                    ticket_exp_str = Some(
                        urlencoding::decode(v)
                            .unwrap_or(std::borrow::Cow::Borrowed(v))
                            .into_owned(),
                    );
                } else if decoded_k == "version_id" {
                    has_version_id = true;
                }
            }
        }

        let sig = match ticket_sig {
            Some(s) if !s.trim().is_empty() => s,
            _ => {
                return Err(AxiomError::new(
                    "AUTH_TICKET_INVALID",
                    "Missing or empty capability ticket signature",
                    axum::http::StatusCode::FORBIDDEN,
                ));
            }
        };

        let exp = ticket_exp_str
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);

        let (ns, key) = match stripped.split_once('/') {
            Some((n, k)) => (n, k),
            None => {
                return Err(AxiomError::new(
                    "BAD_REQUEST",
                    "Invalid blob path structure",
                    axum::http::StatusCode::BAD_REQUEST,
                ));
            }
        };

        let decoded_ns = urlencoding::decode(ns).unwrap_or(std::borrow::Cow::Borrowed(ns));
        let decoded_key = urlencoding::decode(key).unwrap_or(std::borrow::Cow::Borrowed(key));

        // Ticket signatures sign the object key only. Never let a ticket authenticate
        // subresource routes where the extra path segment would be parsed as part of the key.
        let is_subresource_route = ["tags/", "versions/", "verify/"]
            .iter()
            .any(|prefix| decoded_key.starts_with(prefix));
        if is_subresource_route {
            return Err(AxiomError::new(
                "AUTH_TICKET_FORBIDDEN",
                "Capability tickets cannot access blob subresources",
                axum::http::StatusCode::FORBIDDEN,
            ));
        }

        let op = match *req.method() {
            axum::http::Method::GET | axum::http::Method::HEAD => "READ",
            axum::http::Method::PUT => "WRITE",
            _ => "UNKNOWN",
        };

        let secret = axiom_blob::tickets::get_ticket_secret();

        // 1. Verify cryptographic HMAC signature
        if let Err(e) =
            axiom_blob::tickets::verify_ticket(secret, &decoded_ns, &decoded_key, op, exp, &sig)
        {
            return Err(AxiomError::new(
                "AUTH_TICKET_INVALID",
                &format!("Capability ticket verification failed: {}", e),
                axum::http::StatusCode::FORBIDDEN,
            ));
        }

        if has_version_id {
            return Err(AxiomError::new(
                "AUTH_TICKET_FORBIDDEN",
                "Capability tickets cannot access object versions",
                axum::http::StatusCode::FORBIDDEN,
            ));
        }

        // 2. Instant cache check: if marked revoked or deleted in RAM, reject immediately
        let cache_revoked_key = format!("ticket:revoked:{}", sig);
        if axiom_cache::CacheEngine::get(&cache_revoked_key)
            .await
            .is_some()
        {
            return Err(AxiomError::new(
                "AUTH_TICKET_REVOKED",
                "Capability ticket has been revoked or deleted by an administrator",
                axum::http::StatusCode::FORBIDDEN,
            ));
        }

        // 3. Check active validity cache or SQLite registry
        let cache_valid_key = format!("ticket:valid:{}", sig);
        let is_cached_valid = axiom_cache::CacheEngine::get(&cache_valid_key)
            .await
            .is_some();

        if !is_cached_valid {
            let is_active = axiom_metadata::MetadataStore::is_blob_ticket_active(&sig)
                .await
                .unwrap_or(false);

            if !is_active {
                // Immediately register tombstone in RAM cache so repeated checks are instant
                axiom_cache::CacheEngine::set(
                    &cache_revoked_key,
                    bytes::Bytes::from_static(b"1"),
                    86_400,
                    axiom_cache::Durability::MemoryOnly,
                )
                .await;

                return Err(AxiomError::new(
                    "AUTH_TICKET_REVOKED",
                    "Capability ticket has been revoked or deleted by an administrator",
                    axum::http::StatusCode::FORBIDDEN,
                ));
            }

            // Positive cache active status for min(remaining TTL, 300) seconds
            let now_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let ttl = (exp - now_unix).clamp(5, 300) as u64;
            axiom_cache::CacheEngine::set(
                &cache_valid_key,
                bytes::Bytes::from_static(b"1"),
                ttl,
                axiom_cache::Durability::MemoryOnly,
            )
            .await;
        }

        // Inject ticket identity context; role is set to "ticket" which PolicyEngine
        // strictly restricts from executing DELETE mutations.
        let ctx = AuthContext {
            api_key_name: format!("ticket:{}:{}", decoded_ns, decoded_key),
            role: Some("ticket".to_string()),
            mode: if op == "READ" {
                axiom_core::ServerMode::Readonly
            } else {
                axiom_core::ServerMode::Readwrite
            },
            db_scope: vec![decoded_ns.to_string()],
            ..Default::default()
        };
        req.extensions_mut().insert(ctx);
        return Ok(next.run(req).await);
    }

    // Check for administrative session token (via Bearer header or Cookie).
    // Session tokens have the "axm_sess_" prefix. Match on prefix, not fixed length,
    // so the check stays correct even if the UUID representation changes.
    let mut session_id_opt = None;
    if let Some(raw_token) = raw_token_opt {
        if raw_token.starts_with("axm_sess_") {
            session_id_opt = Some(raw_token);
        }
    }
    if session_id_opt.is_none() {
        if let Some(cookie_hdr) = req.headers().get("Cookie").and_then(|h| h.to_str().ok()) {
            for part in cookie_hdr.split(';') {
                let trimmed = part.trim();
                if let Some(val) = trimmed.strip_prefix("axiom_session=") {
                    session_id_opt = Some(val);
                    break;
                }
            }
        }
    }

    if let Some(session_id) = session_id_opt {
        if let Some(ctx) = resolve_session_context(session_id).await {
            req.extensions_mut().insert(ctx);
            return Ok(next.run(req).await);
        }
    }

    // Fast-path: Unauthenticated public blob reads (/api/v1/blobs/public/:namespace/*key)
    // Handler validates that target namespace has is_public == true.
    if let Some(stripped) = stripped_blob_path {
        if stripped.starts_with("public/")
            && (*req.method() == axum::http::Method::GET
                || *req.method() == axum::http::Method::HEAD)
        {
            let ctx = AuthContext {
                api_key_name: "public:anonymous".to_string(),
                role: Some("public".to_string()),
                ..Default::default()
            };
            req.extensions_mut().insert(ctx);
            return Ok(next.run(req).await);
        }
    }

    axiom_metrics::MetricsEngine::record_auth_failure("invalid_credentials");

    Err(AxiomError::new(
        "UNAUTHORIZED",
        "Missing or invalid API key or administrative session.",
        axum::http::StatusCode::UNAUTHORIZED,
    ))
}
