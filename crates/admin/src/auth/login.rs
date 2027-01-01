use axum::{http::StatusCode, response::IntoResponse, Json};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

use axiom_core::AxiomError;
use axiom_metadata::store::MetadataStore;

use super::trusted_device::{
    create_trusted_device_token, verify_trusted_device_token, ACCOUNT_LOCKOUT_WINDOW_SECS,
    MAX_ACCOUNT_FAILED_ATTEMPTS, MAX_TRUSTED_ACCOUNT_FAILED_ATTEMPTS, TRUSTED_DEVICE_TTL_SECS,
};
use super::LOGIN_SESSION_TTL_SECS;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

/// Verifies admin credentials and issues a session token and cookie.
/// CONTRACT:
///  - Precondition: `payload` contains non-empty username (<= 128 chars) and password (<= 256 chars).
///  - Pre-Argon2 Defense:
///    1. Cheap input bounds validation (0ms, 0 CPU).
///    2. Trusted-device cookie detection (`axiom_trusted_device`).
///    3. Distributed per-account sliding window rate limiting across all IPs.
///    4. Argon2 concurrency bounding via semaphore in `MetadataStore::verify_user`.
///  - Returns: Session token, session cookie, and trusted device cookie.
///  - Side effects: Inserts session row and resets failed account counters on success.
pub async fn login_handler(
    headers: axum::http::HeaderMap,
    Json(payload): Json<LoginRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    // 1. Cheap Input Format and Length Pre-validation (Zero CPU Burn)
    let username = payload.username.trim();
    if username.is_empty()
        || username.len() > 128
        || payload.password.is_empty()
        || payload.password.len() > 256
    {
        return Err(AxiomError::new(
            "INVALID_INPUT",
            "Username or password does not meet length requirements",
            StatusCode::BAD_REQUEST,
        ));
    }

    let device_secret =
        match MetadataStore::get_or_create_system_secret("trusted_device_hmac_key").await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("Failed to retrieve system secret for trusted device: {}", e);
                return Err(AxiomError::new(
                    "INTERNAL_SECURITY_ERROR",
                    "Internal security configuration error",
                    StatusCode::INTERNAL_SERVER_ERROR,
                ));
            }
        };

    // 2. Evaluate Trusted Device Cookie
    let mut is_trusted_device = false;
    if let Some(cookie_hdr) = headers
        .get(axum::http::header::COOKIE)
        .and_then(|h| h.to_str().ok())
    {
        for cookie_part in cookie_hdr.split(';') {
            let trimmed = cookie_part.trim();
            if let Some(token_val) = trimmed.strip_prefix("axiom_trusted_device=") {
                if verify_trusted_device_token(token_val, username, &device_secret) {
                    is_trusted_device = true;
                    break;
                }
            }
        }
    }

    // 3. Distributed Per-Account Rate Limiting (Prevents CPU exhaustion across distributed IPs)
    let account_key = format!("rl:account:{}", username.to_lowercase());
    let allowed_attempts = if is_trusted_device {
        MAX_TRUSTED_ACCOUNT_FAILED_ATTEMPTS
    } else {
        MAX_ACCOUNT_FAILED_ATTEMPTS
    };

    let current_failures: u32 = axiom_cache::CacheEngine::get(&account_key)
        .await
        .and_then(|b| String::from_utf8(b.to_vec()).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    if current_failures >= allowed_attempts {
        axiom_metrics::MetricsEngine::record_auth_failure("account_locked");
        return Err(AxiomError::new(
            "ACCOUNT_LOCKED",
            "Account temporarily locked due to excessive failed attempts. Please try again later.",
            StatusCode::TOO_MANY_REQUESTS,
        ));
    }

    // 4. Compute-Intensive Password Verification (Semaphore-guarded on blocking thread)
    let verify_res = MetadataStore::verify_user(username, &payload.password).await;
    let canonical_user = match verify_res {
        Ok(Some(u)) => u,
        Ok(None) => {
            axiom_metrics::MetricsEngine::record_auth_failure("invalid_admin_password");
            let new_failures = current_failures.saturating_add(1);
            axiom_cache::CacheEngine::set(
                &account_key,
                bytes::Bytes::from(new_failures.to_string()),
                ACCOUNT_LOCKOUT_WINDOW_SECS,
                axiom_cache::Durability::Ephemeral,
            )
            .await;

            return Err(AxiomError::new(
                "INVALID_CREDENTIALS",
                "Invalid administrative username or password",
                StatusCode::UNAUTHORIZED,
            ));
        }
        Err(err) if err == "SERVER_BUSY_AUTH_THROTTLED" => {
            axiom_metrics::MetricsEngine::record_auth_failure("server_busy_throttled");
            return Err(AxiomError::new(
                "SERVER_BUSY",
                "Authentication service is operating under high load. Please retry shortly.",
                StatusCode::SERVICE_UNAVAILABLE,
            ));
        }
        Err(e) => {
            return Err(AxiomError::new(
                "AUTH_FAILED",
                &e,
                StatusCode::INTERNAL_SERVER_ERROR,
            ));
        }
    };

    // 5. Successful Login: Clear Account Failures and Issue Tokens
    axiom_cache::CacheEngine::set(
        &account_key,
        bytes::Bytes::from("0"),
        ACCOUNT_LOCKOUT_WINDOW_SECS,
        axiom_cache::Durability::Ephemeral,
    )
    .await;
    let canonical_account_key = format!("rl:account:{}", canonical_user.to_lowercase());
    if canonical_account_key != account_key {
        axiom_cache::CacheEngine::set(
            &canonical_account_key,
            bytes::Bytes::from("0"),
            ACCOUNT_LOCKOUT_WINDOW_SECS,
            axiom_cache::Durability::Ephemeral,
        )
        .await;
    }

    let session_id = MetadataStore::create_session(&canonical_user, LOGIN_SESSION_TTL_SECS)
        .await
        .map_err(|e| {
            AxiomError::new(
                "SESSION_CREATION_FAILED",
                &e,
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })?;

    let config = axiom_core::ConfigManager::get();
    let is_https = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("https"))
        .unwrap_or(false)
        || !config.server.tls_cert.is_empty();
    let secure_flag = if is_https { "; Secure" } else { "" };
    let (trusted_token, _) = create_trusted_device_token(&canonical_user, &device_secret);
    let cookie_header = format!(
        "axiom_session={}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{}",
        session_id, LOGIN_SESSION_TTL_SECS, secure_flag
    );
    let trusted_cookie_header = format!(
        "axiom_trusted_device={}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{}",
        trusted_token, TRUSTED_DEVICE_TTL_SECS, secure_flag
    );

    let mut headers_map = axum::http::HeaderMap::new();
    if let Ok(val) = axum::http::HeaderValue::from_str(&cookie_header) {
        headers_map.append(axum::http::header::SET_COOKIE, val);
    }
    if let Ok(val) = axum::http::HeaderValue::from_str(&trusted_cookie_header) {
        headers_map.append(axum::http::header::SET_COOKIE, val);
    }

    let expires_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
        + LOGIN_SESSION_TTL_SECS;

    let user_record = MetadataStore::get_user_by_username(&canonical_user)
        .await
        .ok()
        .flatten();

    Ok((
        headers_map,
        Json(json!({
            "success": true,
            "data": {
                "token": session_id,
                "session_token": session_id,
                "username": canonical_user,
                "user": user_record,
                "expires_at": expires_at
            },
            "error": Value::Null
        })),
    ))
}
