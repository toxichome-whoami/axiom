use axum::{http::StatusCode, response::IntoResponse, Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use axiom_core::{AuthContext, AxiomError};
use axiom_metadata::store::MetadataStore;

use super::SETUP_SESSION_TTL_SECS;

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
