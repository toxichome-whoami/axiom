/*
 * Rate limiting middleware enforcing dual-bucket (IP and API key) request throttling.
 * Owned by: crates/security
 * Key deps: axum, axiom_core, axiom_cache, crate::ban_list
 * Invariants: Volumetric IP limits evaluate before downstream handlers; proxy headers only trusted for configured peer IPs.
 * Last structural change: Phase 0 cleanup adding S1 wildcard proxy warning and S2 per-key throttling bucket.
 */

use axiom_core::AxiomError;
use axiom_core::ConfigManager;
use axum::{extract::Request, middleware::Next, response::Response};
use base64::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};

// â”€â”€â”€ Startup Security Warnings â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
// Emitted once if an insecure wildcard proxy configuration is detected.
static WILDCARD_PROXY_WARNED: AtomicBool = AtomicBool::new(false);

/// Resolves client IP address from TCP peer address and trusted forwarding headers.
pub fn resolve_client_ip(req: &Request, config: &axiom_core::AxiomConfig) -> String {
    let mut client_ip = "127.0.0.1".to_string();
    if let Some(connect_info) = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
    {
        client_ip = connect_info.0.ip().to_string();
    }

    let has_wildcard_proxy = config.server.trusted_proxies.iter().any(|p| p == "*");
    if has_wildcard_proxy && !WILDCARD_PROXY_WARNED.swap(true, Ordering::Relaxed) {
        // Warning: trusted_proxies = ["*"] allows arbitrary IP spoofing via X-Forwarded-For
        tracing::warn!("SECURITY WARNING: trusted_proxies contains '*' â€” client IP can be spoofed via X-Forwarded-For headers! Do NOT use '*' in production!");
    }

    if config.server.trusted_proxies.contains(&client_ip) || has_wildcard_proxy {
        if let Some(forwarded) = req
            .headers()
            .get("x-forwarded-for")
            .or_else(|| req.headers().get("x-real-ip"))
        {
            if let Ok(fwd_str) = forwarded.to_str() {
                // Take leftmost hop but validate it parses as an IP; ignore spoofed garbage.
                // Full rightmost-untrusted-chain validation is proxy-specific; at minimum
                // never accept `host:port` or non-IP tokens as client_ip.
                if let Some(first) = fwd_str.split(',').next().map(str::trim) {
                    if first.parse::<std::net::IpAddr>().is_ok() {
                        client_ip = first.to_string();
                    } else {
                        tracing::debug!("Ignoring invalid X-Forwarded-For value");
                    }
                }
            }
        }
    }

    client_ip
}

/// Evaluates client rate limits across IP and API-key buckets before allowing request downstream.
/// CONTRACT:
///  - Precondition: Request must be accepted by upstream WAF.
///  - Returns `Ok(Response)` with `x-ratelimit-*` headers attached on success.
///  - Throws `AxiomError(RATE_LIMIT_EXCEEDED, 429)` or `AxiomError(BANNED, 403)`.
///  - Side effects: Increments hit counters in cache backend; may record IP penalties.
///  - Idempotent: No (modifies sliding window counter state).
pub async fn rate_limit_middleware(req: Request, next: Next) -> Result<Response, AxiomError> {
    let config = req
        .extensions()
        .get::<std::sync::Arc<axiom_core::AxiomConfig>>()
        .cloned()
        .unwrap_or_else(ConfigManager::get);

    if !config.rate_limit.enabled {
        return Ok(next.run(req).await);
    }

    // â”€â”€â”€ IP Resolution â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
    // Resolve peer TCP address. Only trust forwarding headers if peer is in trusted_proxies list.
    let client_ip = resolve_client_ip(&req, &config);

    // Short-circuit banned IP addresses immediately
    let (is_banned, reason) = crate::ban_list::BanList::is_ip_banned(&client_ip);
    if is_banned {
        return Err(AxiomError::new(
            "BANNED",
            &format!("Your IP is banned: {}", reason),
            axum::http::StatusCode::FORBIDDEN,
        ));
    }

    // Check IP allowlist bypass (e.g., internal monitoring or metrics scrapers).
    // SECURITY (H-3): entries must be exact IPs or CIDR; `host:port` entries
    // (e.g. "localhost:4500") never match and are logged; trailing-`*`
    // wildcards are only honored as full-octet prefixes (e.g. "10.0.0.") and
    // operators should prefer explicit CIDR allowlisting.
    let mut is_allowed = false;
    for allowed in &config.server.allowed_ips {
        if allowed.contains(':') && !allowed.ends_with("::") && allowed.matches(':').count() < 2 {
            // Likely `host:port` confusion (never a valid client IP) â€” fail closed.
            tracing::warn!(
                "Ignoring invalid allowed_ips entry '{}' (host:port never matches client IP)",
                allowed
            );
            continue;
        }
        if allowed.ends_with('*') {
            let prefix = &allowed[..allowed.len() - 1];
            // Require prefix to end on an octet boundary to avoid "10.0.0.1*" style over-match.
            if !prefix.ends_with('.') {
                tracing::warn!("Ignoring over-broad allowed_ips wildcard '{}' (must end at octet boundary, e.g. '10.0.0.*')", allowed);
                continue;
            }
            if client_ip.starts_with(prefix) {
                is_allowed = true;
                break;
            }
        } else if allowed == &client_ip {
            is_allowed = true;
            break;
        }
    }

    if is_allowed {
        return Ok(next.run(req).await);
    }

    let ip_limit = config.rate_limit.max_requests;
    let window = config.rate_limit.window as u32;

    // â”€â”€â”€ IP Rate Limit Evaluation â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
    let ip_limits_key = format!("rl:ip:{}", client_ip);
    let ip_penalty_key = format!("penalty:{}", client_ip);

    let (ip_violated, ip_current_count) = if config.rate_limit.backend == "turso" {
        axiom_cache::TursoCache::check_rate_limit(
            &client_ip,
            window,
            ip_limit as u32,
            config.rate_limit.burst as u32,
            config.rate_limit.penalty_cooldown as u32,
            config.rate_limit.penalty_threshold as u32,
        )
        .await
    } else {
        axiom_cache::CacheEngine::check_rate_limit(
            &ip_limits_key,
            window,
            ip_limit as u32,
            &ip_penalty_key,
            config.rate_limit.penalty_cooldown as u32,
            config.rate_limit.penalty_threshold as u32,
        )
    };

    if ip_violated {
        axiom_metrics::MetricsEngine::record_rate_limit_rejection();
        if config.rate_limit.penalty_cooldown > 0 && ip_current_count == 0 {
            crate::ban_list::BanList::ban_ip_with_ttl(
                &client_ip,
                "Rate limit penalty threshold breached",
                config.rate_limit.penalty_cooldown as u64,
            );
        }
        return Err(AxiomError::new(
            "RATE_LIMIT_EXCEEDED",
            "Rate limit exceeded or IP temporarily blocked.",
            axum::http::StatusCode::TOO_MANY_REQUESTS,
        ));
    }

    // â”€â”€â”€ Key-Based Rate Limit Evaluation (S2 Bypass Defense) â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
    // Throttles by API key identifier even if the attacker rotates source IP addresses.
    let mut effective_limit = ip_limit;
    let mut effective_count = ip_current_count as i32;

    let mut key_name_opt = None;
    if let Some(key_header) = req
        .headers()
        .get("x-axiom-key")
        .or_else(|| req.headers().get("x-api-key"))
    {
        if let Ok(token_str) = key_header.to_str() {
            if let Ok(decoded) = BASE64_STANDARD.decode(token_str) {
                if let Ok(ident) = String::from_utf8(decoded) {
                    if let Some((key_name, _)) = ident.split_once(':') {
                        key_name_opt = Some(key_name.to_string());
                    }
                }
            }
        }
    } else if let Some(auth_hdr) = req
        .headers()
        .get("Authorization")
        .and_then(|h| h.to_str().ok())
    {
        if let Some(stripped) = auth_hdr.strip_prefix("Bearer ") {
            if let Ok(decoded) = BASE64_STANDARD.decode(stripped) {
                if let Ok(ident) = String::from_utf8(decoded) {
                    if let Some((key_name, _)) = ident.split_once(':') {
                        key_name_opt = Some(key_name.to_string());
                    }
                }
            }
        }
    }

    if let Some(key_name) = key_name_opt {
        let snapshot = axiom_metadata::snapshot::get_snapshot();
        let key_limit = snapshot
            .keys
            .get(&key_name)
            .and_then(|k| {
                if k.rate_limit_override > 0 {
                    Some(k.rate_limit_override as i32)
                } else {
                    None
                }
            })
            .unwrap_or(ip_limit);

        let key_rl_key = format!("rl:key:{}", key_name);
        let key_penalty_key = format!("penalty:key:{}", key_name);

        let (key_violated, key_count) = axiom_cache::CacheEngine::check_rate_limit(
            &key_rl_key,
            window,
            key_limit as u32,
            &key_penalty_key,
            config.rate_limit.penalty_cooldown as u32,
            config.rate_limit.penalty_threshold as u32,
        );

        if key_violated {
            axiom_metrics::MetricsEngine::record_rate_limit_rejection();
            if config.rate_limit.penalty_cooldown > 0 && key_count == 0 {
                crate::ban_list::BanList::ban_key_with_ttl(
                    &key_name,
                    "API key rate limit penalty threshold breached",
                    config.rate_limit.penalty_cooldown as u64,
                );
            }
            return Err(AxiomError::new(
                "RATE_LIMIT_EXCEEDED",
                "API key rate limit exceeded.",
                axum::http::StatusCode::TOO_MANY_REQUESTS,
            ));
        }

        // Enforce the more restrictive of the two counters for telemetry headers
        if key_limit < effective_limit {
            effective_limit = key_limit;
            effective_count = key_count as i32;
        }
    }

    let mut response = next.run(req).await;

    let remaining = std::cmp::max(0, effective_limit - effective_count);
    response.headers_mut().insert(
        "x-ratelimit-limit",
        axum::http::HeaderValue::from(effective_limit.max(0) as u64),
    );
    response.headers_mut().insert(
        "x-ratelimit-remaining",
        axum::http::HeaderValue::from(remaining as u64),
    );

    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request, http::StatusCode, routing::get, Router};
    use once_cell::sync::Lazy;
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use tower::ServiceExt;

    static TEST_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

    fn build_rl_test_app() -> Router {
        Router::new()
            .route("/test", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(rate_limit_middleware))
    }

    #[tokio::test]
    async fn test_rate_limit_disabled_passes_unconditionally() {
        let _guard = TEST_LOCK.lock().await;
        let mut cfg = axiom_core::AxiomConfig::default();
        cfg.rate_limit.enabled = false;
        let cfg_arc = Arc::new(cfg);

        let app = build_rl_test_app();
        let mut req = Request::get("/test").body(Body::empty()).unwrap();
        req.extensions_mut().insert(cfg_arc);

        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_rate_limit_allowed_ips_bypass() {
        let _guard = TEST_LOCK.lock().await;
        let mut cfg = axiom_core::AxiomConfig::default();
        cfg.rate_limit.enabled = true;
        cfg.rate_limit.max_requests = 0; // limit 0 would block everyone
        cfg.server.allowed_ips = vec!["127.0.0.1".to_string()];
        let cfg_arc = Arc::new(cfg);

        let app = build_rl_test_app();
        let mut req = Request::get("/test").body(Body::empty()).unwrap();
        req.extensions_mut().insert(cfg_arc);

        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_rate_limit_enforcement_and_headers() {
        let _guard = TEST_LOCK.lock().await;
        axiom_cache::CacheEngine::flush().await;

        let mut cfg = axiom_core::AxiomConfig::default();
        cfg.rate_limit.enabled = true;
        cfg.rate_limit.max_requests = 2;
        cfg.rate_limit.window = 60;
        cfg.server.allowed_ips = Vec::new(); // empty
        let cfg_arc = Arc::new(cfg);

        // 1st request -> ok
        let app = build_rl_test_app();
        let mut req1 = Request::get("/test").body(Body::empty()).unwrap();
        req1.extensions_mut().insert(cfg_arc.clone());
        let res1 = app.oneshot(req1).await.unwrap();
        assert_eq!(res1.status(), StatusCode::OK);
        assert_eq!(res1.headers().get("x-ratelimit-remaining").unwrap(), "1");

        // 2nd request -> ok
        let app = build_rl_test_app();
        let mut req2 = Request::get("/test").body(Body::empty()).unwrap();
        req2.extensions_mut().insert(cfg_arc.clone());
        let res2 = app.oneshot(req2).await.unwrap();
        assert_eq!(res2.status(), StatusCode::OK);
        assert_eq!(res2.headers().get("x-ratelimit-remaining").unwrap(), "0");

        // 3rd request -> 429 Too Many Requests
        let app = build_rl_test_app();
        let mut req3 = Request::get("/test").body(Body::empty()).unwrap();
        req3.extensions_mut().insert(cfg_arc.clone());
        let res3 = app.oneshot(req3).await.unwrap();
        assert_eq!(res3.status(), StatusCode::TOO_MANY_REQUESTS);

        axiom_cache::CacheEngine::flush().await;
    }

    #[tokio::test]
    async fn test_rate_limit_banned_ip_rejected() {
        let _guard = TEST_LOCK.lock().await;
        let banned_ip = "198.51.100.99";
        crate::ban_list::BanList::ban_ip(banned_ip, "test manual ban");

        let mut cfg = axiom_core::AxiomConfig::default();
        cfg.rate_limit.enabled = true;
        cfg.server.trusted_proxies = vec!["127.0.0.1".to_string()];
        let cfg_arc = Arc::new(cfg);

        let app = build_rl_test_app();
        let mut req = Request::get("/test")
            .header("x-forwarded-for", banned_ip)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(cfg_arc);

        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
}
