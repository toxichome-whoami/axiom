use axum::{http::StatusCode, response::IntoResponse, Extension, Json};
use serde_json::{json, Value};

use axiom_core::{AuthContext, AxiomError};
use axiom_metadata::store::MetadataStore;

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
