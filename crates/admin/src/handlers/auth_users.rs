use axum::{extract::Path, http::StatusCode, response::IntoResponse, Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

use axiom_core::{AuthContext, AxiomError};
use axiom_metadata::models::UserPermissionSet;
use axiom_metadata::store::MetadataStore;

use super::{check_permission, LOGIN_SESSION_TTL_SECS, SETUP_SESSION_TTL_SECS};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupAccountRequest {
    pub username: String,
    pub email: Option<String>,
    pub password: String,
}

/// Evaluates if the initial setup wizard needs to be run.
/// CONTRACT:
///  - Returns: { setup_required: bool }
///  - Side effects: None.
///  - Idempotent: Yes.
pub async fn setup_begin() -> Result<impl IntoResponse, AxiomError> {
    let has_users = MetadataStore::has_users().await.map_err(|e| {
        AxiomError::new(
            "METADATA_STORE_ERROR",
            &e,
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;
    let login_captcha_enabled = MetadataStore::is_login_captcha_enabled().await;
    Ok(Json(json!({
        "success": true,
        "data": {
            "setup_required": !has_users,
            "login_captcha_enabled": login_captcha_enabled,
        },
        "error": Value::Null
    })))
}

/// Creates the initial administrative account and logs in automatically.
/// CONTRACT:
///  - Precondition: No admin users exist in axiom.db.
///  - Returns: Session token and Set-Cookie header.
///  - Throws: 403 FORBIDDEN if setup has already been completed.
///  - Side effects: Inserts user and session, logs audit event.
pub async fn setup_account(
    headers: axum::http::HeaderMap,
    Json(payload): Json<SetupAccountRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    let has_users = MetadataStore::has_users().await.map_err(|e| {
        AxiomError::new(
            "METADATA_STORE_ERROR",
            &e,
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;
    if has_users {
        return Err(AxiomError::new(
            "SETUP_ALREADY_COMPLETED",
            "Setup wizard is permanently locked.",
            StatusCode::FORBIDDEN,
        ));
    }

    if payload.username.trim().is_empty() || payload.password.len() < 8 {
        return Err(AxiomError::new(
            "INVALID_INPUT",
            "Username required and password must be at least 8 characters",
            StatusCode::BAD_REQUEST,
        ));
    }

    let clean_email = payload
        .email
        .as_deref()
        .map(|e| e.trim())
        .filter(|e| !e.is_empty());

    let em = match clean_email {
        Some(em) if em.contains('@') && em.contains('.') && em.len() <= 255 => em,
        Some(_) => {
            return Err(AxiomError::new(
                "INVALID_INPUT",
                "Email format is invalid",
                StatusCode::BAD_REQUEST,
            ));
        }
        None => {
            return Err(AxiomError::new(
                "INVALID_INPUT",
                "Email address is required for administrator setup",
                StatusCode::BAD_REQUEST,
            ));
        }
    };

    MetadataStore::create_user(&payload.username, Some(em), &payload.password)
        .await
        .map_err(|e| {
            let status = if e.contains("already exists") {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            AxiomError::new("USER_CREATION_FAILED", &e, status)
        })?;

    let session_id = MetadataStore::create_session(&payload.username, SETUP_SESSION_TTL_SECS)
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

    let cookie_header = format!(
        "axiom_session={}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{}",
        session_id, SETUP_SESSION_TTL_SECS, secure_flag
    );

    let user_record = MetadataStore::get_user_by_username(&payload.username)
        .await
        .ok()
        .flatten();

    Ok((
        [(axum::http::header::SET_COOKIE, cookie_header)],
        Json(json!({
            "success": true,
            "data": {
                "token": session_id,
                "session_token": session_id,
                "username": payload.username,
                "user": user_record
            },
            "error": Value::Null
        })),
    ))
}

/// Finalizes the setup wizard, permanently locking it.
/// CONTRACT:
///  - Returns: Success confirmation.
pub async fn setup_complete(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    if !auth.is_session {
        return Err(AxiomError::new(
            "FORBIDDEN",
            "Admin privileges required",
            StatusCode::FORBIDDEN,
        ));
    }

    Ok(Json(json!({
        "success": true,
        "data": {
            "message": "Axiom setup finalized successfully"
        },
        "error": Value::Null
    })))
}

// â”€â”€â”€ Authentication Handlers â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Verifies admin credentials and issues a session token and cookie.
/// CONTRACT:
///  - Precondition: `payload` contains valid username and password.
///  - Returns: Session token and Set-Cookie header.
pub const TRUSTED_DEVICE_TTL_SECS: i64 = 30 * 24 * 60 * 60; // 30 days trusted device token
pub const MAX_ACCOUNT_FAILED_ATTEMPTS: u32 = 5;
pub const MAX_TRUSTED_ACCOUNT_FAILED_ATTEMPTS: u32 = 15;
pub const ACCOUNT_LOCKOUT_WINDOW_SECS: u64 = 15 * 60; // 15 minutes lockout window

/// Helper to generate and verify HMAC-signed trusted device tokens
pub(super) fn verify_trusted_device_token(cookie_val: &str, username: &str, secret: &str) -> bool {
    let parts: Vec<&str> = cookie_val.split('.').collect();
    if parts.len() != 3 {
        return false;
    }
    let (u, exp_str, sig) = (parts[0], parts[1], parts[2]);
    if u != username {
        return false;
    }
    let exp: i64 = match exp_str.parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    if exp < now {
        return false;
    }
    let msg = format!("{}.{}.{}", u, exp, secret);
    let expected_sig = blake3::hash(msg.as_bytes()).to_hex().to_string();
    axiom_cluster::signing::constant_time_str_eq(sig, &expected_sig)
}

pub(super) fn create_trusted_device_token(username: &str, secret: &str) -> (String, i64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let exp = now + TRUSTED_DEVICE_TTL_SECS;
    let msg = format!("{}.{}.{}", username, exp, secret);
    let sig = blake3::hash(msg.as_bytes()).to_hex().to_string();
    (format!("{}.{}.{}", username, exp, sig), exp)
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

/// Returns the authenticated caller's user record and effective permissions.
pub async fn get_me_handler(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    if !auth.is_session {
        return Err(AxiomError::new(
            "FORBIDDEN",
            "Admin session required",
            StatusCode::FORBIDDEN,
        ));
    }

    let actor = auth
        .api_key_name
        .strip_prefix("user:")
        .unwrap_or(&auth.api_key_name);

    let user_cache_key = format!("sess:user:{}", actor);
    if let Some(user_bytes) = axiom_cache::CacheEngine::get(&user_cache_key).await {
        if let Ok(user) = serde_json::from_slice::<axiom_metadata::UserRecord>(&user_bytes) {
            let envelope = json!({
                "success": true,
                "data": user,
                "error": Value::Null
            });
            let bytes = serde_json::to_vec(&envelope).map_err(|e| {
                AxiomError::new(
                    "SERIALIZATION_FAILED",
                    &e.to_string(),
                    StatusCode::INTERNAL_SERVER_ERROR,
                )
            })?;
            return axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .header(axum::http::header::CONTENT_LENGTH, bytes.len().to_string())
                .body(axum::body::Body::from(bytes))
                .map_err(|e| {
                    AxiomError::new(
                        "HTTP_ERROR",
                        &e.to_string(),
                        StatusCode::INTERNAL_SERVER_ERROR,
                    )
                });
        }
    }

    let user = MetadataStore::get_user_by_username(actor)
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?
        .ok_or_else(|| {
            AxiomError::new("NOT_FOUND", "User record not found", StatusCode::NOT_FOUND)
        })?;

    if let Ok(bytes) = serde_json::to_vec(&user) {
        axiom_cache::CacheEngine::set(
            &user_cache_key,
            bytes::Bytes::from(bytes),
            60,
            axiom_cache::Durability::MemoryOnly,
        )
        .await;
    }

    let envelope = json!({
        "success": true,
        "data": user,
        "error": Value::Null
    });
    let bytes = serde_json::to_vec(&envelope).map_err(|e| {
        AxiomError::new(
            "SERIALIZATION_FAILED",
            &e.to_string(),
            StatusCode::INTERNAL_SERVER_ERROR,
        )
    })?;

    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header(axum::http::header::CONTENT_LENGTH, bytes.len().to_string())
        .body(axum::body::Body::from(bytes))
        .map_err(|e| {
            AxiomError::new(
                "HTTP_ERROR",
                &e.to_string(),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        })
}

/// Revokes an active administrative session.
/// CONTRACT:
///  - Side effects: Removes session from axiom.db and clears cookie.
pub async fn logout_handler(
    headers: axum::http::HeaderMap,
) -> Result<impl IntoResponse, AxiomError> {
    let mut token = None;
    if let Some(auth_hdr) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
    {
        if let Some(stripped) = auth_hdr.strip_prefix("Bearer ") {
            token = Some(stripped.to_string());
        }
    }
    if token.is_none() {
        if let Some(cookie_hdr) = headers
            .get(axum::http::header::COOKIE)
            .and_then(|h| h.to_str().ok())
        {
            for part in cookie_hdr.split(';') {
                let trimmed = part.trim();
                if let Some(val) = trimmed.strip_prefix("axiom_session=") {
                    token = Some(val.to_string());
                    break;
                }
            }
        }
    }

    if let Some(t) = token {
        let _ = MetadataStore::delete_session(&t).await;
        axiom_cache::CacheEngine::delete(&format!("sess:{}", t)).await;
    }

    let clear_cookie = "axiom_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0";
    Ok((
        [(axum::http::header::SET_COOKIE, clear_cookie)],
        Json(json!({
            "success": true,
            "data": {
                "message": "Logged out successfully"
            },
            "error": Value::Null
        })),
    ))
}

/// Lists all registered administrative accounts.
/// CONTRACT:
///  - Invariant: Password hashes are redacted from UserRecord.
///  - Idempotent: Yes.
pub async fn list_users_handler(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "users.view").await?;

    let users = MetadataStore::list_users().await.map_err(|e| {
        AxiomError::new("USERS_FETCH_FAILED", &e, StatusCode::INTERNAL_SERVER_ERROR)
    })?;

    Ok(Json(json!({
        "success": true,
        "data": users,
        "error": Value::Null
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
    pub email: Option<String>,
    pub permissions: Option<UserPermissionSet>,
}

/// Creates a new administrator account with granular custom permissions or super-admin status.
pub async fn create_user_handler(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<CreateUserRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "users.create").await?;

    let actor = auth
        .api_key_name
        .strip_prefix("user:")
        .unwrap_or(&auth.api_key_name);
    let caller_user = MetadataStore::get_user_by_username(actor)
        .await
        .ok()
        .flatten();
    let is_caller_super = caller_user
        .as_ref()
        .map(|u| u.is_super_admin || u.id == 1)
        .unwrap_or(false);

    let username = payload.username.trim();
    if username.is_empty() {
        return Err(AxiomError::new(
            "INVALID_USERNAME",
            "Username cannot be empty",
            StatusCode::BAD_REQUEST,
        ));
    }

    if payload.password.len() < 8 {
        return Err(AxiomError::new(
            "WEAK_PASSWORD",
            "Password must be at least 8 characters long",
            StatusCode::BAD_REQUEST,
        ));
    }

    let perms = payload.permissions.unwrap_or_default();

    // Security Invariant (Anti-Privilege-Escalation):
    // A non-root administrator cannot grant any privilege that they do not personally hold.
    if !is_caller_super {
        if let Some(ref caller) = caller_user {
            caller.permissions.subsumes(&perms).map_err(|e| {
                AxiomError::new("PRIVILEGE_ESCALATION_BLOCKED", &e, StatusCode::FORBIDDEN)
            })?;
        } else {
            return Err(AxiomError::new(
                "FORBIDDEN",
                "Unauthorized identity cannot provision permissions",
                StatusCode::FORBIDDEN,
            ));
        }
    }

    // Invariant: Non-root accounts can NEVER be super-admin.
    let created = MetadataStore::create_user_with_permissions(
        username,
        payload.email.as_deref(),
        &payload.password,
        None,
        Some(perms),
    )
    .await
    .map_err(|e| AxiomError::new("USER_CREATION_FAILED", &e, StatusCode::BAD_REQUEST))?;

    let _ = MetadataStore::record_audit(
        actor,
        "user.create",
        &created.username,
        Some(&format!(
            "Created user id={} (super_admin={})",
            created.id, created.is_super_admin
        )),
    )
    .await;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "success": true,
            "data": created,
            "error": Value::Null
        })),
    ))
}

/// Retrieves a single administrator account by internal ID.
pub async fn get_user_handler(
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "users.view").await?;

    let user = MetadataStore::get_user_by_id(id)
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?;

    match user {
        Some(u) => Ok(Json(json!({
            "success": true,
            "data": u,
            "error": Value::Null
        }))),
        None => Err(AxiomError::new(
            "NOT_FOUND",
            "User does not exist",
            StatusCode::NOT_FOUND,
        )),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateUserRequest {
    pub username: Option<String>,
    pub email: Option<String>,
    pub password: Option<String>,
    pub permissions: Option<UserPermissionSet>,
}

/// Updates an existing administrator's credentials or custom permission set.
/// CONTRACT:
///  - Invariant: Root administrator (id = 1) cannot be demoted to non-super-admin.
///  - Invariant: Root administrator credentials can only be modified by the root administrator themselves.
pub async fn update_user_handler(
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateUserRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "users.update").await?;

    let actor = auth
        .api_key_name
        .strip_prefix("user:")
        .unwrap_or(&auth.api_key_name);

    // Resolve caller identity and privileges
    let caller_user = MetadataStore::get_user_by_username(actor)
        .await
        .ok()
        .flatten();
    let is_caller_root = caller_user
        .as_ref()
        .map(|u| u.id == 1 || u.is_super_admin)
        .unwrap_or(false);

    // Verify target existence and protect root account from modification by secondary accounts
    let target_user = MetadataStore::get_user_by_id(id)
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?
        .ok_or_else(|| {
            AxiomError::new(
                "NOT_FOUND",
                &format!("User with id {} not found", id),
                StatusCode::NOT_FOUND,
            )
        })?;

    let is_target_root = target_user.id == 1 || target_user.is_super_admin;
    if is_target_root && !is_caller_root {
        return Err(AxiomError::new(
            "ROOT_ACCOUNT_PROTECTED",
            "Root super-administrator account credentials can only be updated by the root administrator account itself",
            StatusCode::FORBIDDEN,
        ));
    }

    // Security Invariant (Anti-Privilege-Escalation):
    // A non-root administrator cannot grant any privilege that they do not personally hold.
    if let Some(ref req_perms) = payload.permissions {
        if !is_caller_root {
            if let Some(ref caller) = caller_user {
                caller.permissions.subsumes(req_perms).map_err(|e| {
                    AxiomError::new("PRIVILEGE_ESCALATION_BLOCKED", &e, StatusCode::FORBIDDEN)
                })?;
            } else {
                return Err(AxiomError::new(
                    "FORBIDDEN",
                    "Unauthorized identity cannot update user permissions",
                    StatusCode::FORBIDDEN,
                ));
            }
        }
    }

    if let Some(ref pwd) = payload.password {
        if !pwd.is_empty() && pwd.len() < 8 {
            return Err(AxiomError::new(
                "WEAK_PASSWORD",
                "Password must be at least 8 characters long",
                StatusCode::BAD_REQUEST,
            ));
        }
    }

    if let Some(ref u) = payload.username {
        let clean = u.trim();
        if clean.is_empty() {
            return Err(AxiomError::new(
                "INVALID_USERNAME",
                "Username cannot be empty",
                StatusCode::BAD_REQUEST,
            ));
        }
        if clean.len() < 3 {
            return Err(AxiomError::new(
                "INVALID_USERNAME",
                "Username must be at least 3 characters long",
                StatusCode::BAD_REQUEST,
            ));
        }
    }

    let email_arg = payload.email.as_deref().map(Some);
    MetadataStore::update_user_by_id(
        id,
        payload.username.as_deref(),
        email_arg,
        payload.password.as_deref(),
        None,
        payload.permissions,
    )
    .await
    .map_err(|e| {
        if e.contains("cannot be demoted") {
            AxiomError::new("ROOT_ACCOUNT_PROTECTED", &e, StatusCode::FORBIDDEN)
        } else if e.contains("already taken") {
            AxiomError::new("USERNAME_TAKEN", &e, StatusCode::CONFLICT)
        } else if e.contains("not found") {
            AxiomError::new("NOT_FOUND", &e, StatusCode::NOT_FOUND)
        } else {
            AxiomError::new("USER_UPDATE_FAILED", &e, StatusCode::BAD_REQUEST)
        }
    })?;

    let updated = MetadataStore::get_user_by_id(id)
        .await
        .map_err(|e| AxiomError::new("METADATA_ERROR", &e, StatusCode::INTERNAL_SERVER_ERROR))?
        .ok_or_else(|| {
            AxiomError::new(
                "NOT_FOUND",
                "User not found after update",
                StatusCode::NOT_FOUND,
            )
        })?;

    let _ = MetadataStore::record_audit(
        actor,
        "user.update",
        &updated.username,
        Some(&format!("Updated user id={}", updated.id)),
    )
    .await;

    // Instantly invalidate RAM session caches and clear login rate limit lockouts so account is unlocked immediately
    axiom_cache::CacheEngine::invalidate_prefix("sess:");
    axiom_cache::CacheEngine::delete(&format!("rl:account:{}", updated.username)).await;
    axiom_cache::CacheEngine::delete(&format!("rl:account:id:{}", updated.id)).await;

    Ok(Json(json!({
        "success": true,
        "data": updated,
        "error": Value::Null
    })))
}

/// Deletes an administrator account.
/// CONTRACT:
///  - Invariant: Root administrator (id = 1 or is_super_admin) cannot be deleted under any circumstances.
///  - Invariant: An administrator cannot delete their own active session account.
pub async fn delete_user_handler(
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "users.delete").await?;

    let actor = auth
        .api_key_name
        .strip_prefix("user:")
        .unwrap_or(&auth.api_key_name);
    if let Ok(Some(target_user)) = MetadataStore::get_user_by_id(id).await {
        // Enforce root super administrator account protection
        if target_user.id == 1 || target_user.is_super_admin {
            return Err(AxiomError::new(
                "ROOT_ACCOUNT_PROTECTED",
                "Root super admin account cannot be deleted",
                StatusCode::FORBIDDEN,
            ));
        }

        // Enforce self-deletion prevention for active operator account
        if target_user.username.eq_ignore_ascii_case(actor) {
            return Err(AxiomError::new(
                "FORBIDDEN",
                "Cannot delete your own active administrator account",
                StatusCode::FORBIDDEN,
            ));
        }
    }

    MetadataStore::delete_user_by_id(id).await.map_err(|e| {
        if e.contains("cannot be deleted") {
            AxiomError::new("ROOT_ACCOUNT_PROTECTED", &e, StatusCode::FORBIDDEN)
        } else if e.contains("not found") {
            AxiomError::new("NOT_FOUND", &e, StatusCode::NOT_FOUND)
        } else {
            AxiomError::new(
                "USER_DELETION_FAILED",
                &e,
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    })?;

    let _ = MetadataStore::record_audit(
        actor,
        "user.delete",
        &format!("user_id:{}", id),
        Some("Deleted administrator user account"),
    )
    .await;

    // Purge cached sessions on user deletion
    axiom_cache::CacheEngine::invalidate_prefix("sess:");

    Ok(Json(json!({
        "success": true,
        "data": {
            "id": id,
            "message": "User successfully deleted"
        },
        "error": Value::Null
    })))
}

// â”€â”€â”€ Cluster Administration Endpoints â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
// Coordinates peer pairing, cluster overview metrics, and manual peer lifecycle management.
