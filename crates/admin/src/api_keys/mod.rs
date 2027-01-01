/*
 * Administrative API key management handlers.
 * Owned by: crates/admin
 * Key deps: axum, base64, serde, serde_json, axiom-core, axiom-metadata
 */

use axum::{extract::Path, http::StatusCode, response::IntoResponse, Extension, Json};
use base64::prelude::*;
use serde::Deserialize;
use serde_json::{json, Value};

use axiom_core::{AuthContext, AxiomError};
use axiom_metadata::store::MetadataStore;

use crate::common::validate_clean_name;
use crate::permissions::check_permission;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateKeyRequest {
    pub name: String,
    pub role: Option<String>,
    pub secret: Option<String>,
    pub rate_limit: Option<i64>,
    pub expires_at: Option<i64>,
}

/// Lists all registered API keys (served directly from the atomic in-memory snapshot with secret hashes redacted).
pub async fn list_keys(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "keys.view").await?;

    let snapshot = axiom_metadata::snapshot::get_snapshot();
    let mut keys: Vec<axiom_metadata::ApiKeyRecord> = snapshot
        .keys
        .values()
        .map(|k| axiom_metadata::ApiKeyRecord {
            name: k.name.clone(),
            secret_hash: Vec::new(),
            role_name: k.role_name.clone(),
            rate_limit: k.rate_limit_override as i64,
            expires_at: k.expires_at,
            created_at: k.created_at,
        })
        .collect();
    keys.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.name.cmp(&b.name))
    });

    let envelope = json!({
        "success": true,
        "data": {
            "keys": keys
        },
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

/// Generates a new API key, stores its BLAKE3 hash, and returns the single-use plaintext token.
/// CONTRACT:
///  - Precondition: `payload.name` must be alphanumeric without colons.
///  - Side effects: Writes to SQLite, triggers snapshot reload, and publishes audit log.
///  - Idempotent: No (creates new key identity).
pub async fn create_key(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<CreateKeyRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "keys.create").await?;

    validate_clean_name("Key name", &payload.name)?;

    let secret = MetadataStore::create_key(
        &payload.name,
        payload.role.as_deref(),
        payload.secret.as_deref(),
        payload.rate_limit.unwrap_or(0),
        payload.expires_at,
    )
    .await
    .map_err(|e| AxiomError::new("KEY_CREATION_FAILED", &e, StatusCode::BAD_REQUEST))?;

    // Format single-use credentials token as base64(name:secret)
    let raw_token = format!("{}:{}", payload.name, secret);
    let encoded_token = BASE64_STANDARD.encode(raw_token.as_bytes());

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "success": true,
            "data": {
                "name": payload.name,
                "role": payload.role,
                "token": encoded_token,
                "secret": secret,
                "note": "Save this token now; the plaintext secret cannot be recovered."
            },
            "error": Value::Null
        })),
    ))
}

/// Deletes an API key identity and immediately evicts it from the active snapshot.
pub async fn delete_key(
    Extension(auth): Extension<AuthContext>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "keys.delete").await?;

    let deleted = MetadataStore::delete_key(&name).await.map_err(|e| {
        AxiomError::new("KEY_DELETION_FAILED", &e, StatusCode::INTERNAL_SERVER_ERROR)
    })?;

    if !deleted {
        return Err(AxiomError::new(
            "KEY_NOT_FOUND",
            "API key does not exist",
            StatusCode::NOT_FOUND,
        ));
    }

    Ok(Json(json!({
        "success": true,
        "data": {
            "message": format!("API key '{}' deleted successfully", name)
        },
        "error": Value::Null
    })))
}

/// Rotates the secret for an existing API key, updates its BLAKE3 hash, and returns the new credentials token.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Precondition: Key `name` must exist in `api_keys` table.
///  - Side effects: Modifies `api_keys` row, appends to `audit_log`, and triggers `sync_snapshot`.
///  - Returns JSON containing the new single-use token and secret.
///  - Idempotent: No (generates a new unique secret).
pub async fn rotate_key(
    Extension(auth): Extension<AuthContext>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "keys.rotate").await?;

    let secret = MetadataStore::rotate_key(&name).await.map_err(|e| {
        if e.contains("not found") {
            AxiomError::new("KEY_NOT_FOUND", &e, StatusCode::NOT_FOUND)
        } else {
            AxiomError::new("KEY_ROTATION_FAILED", &e, StatusCode::INTERNAL_SERVER_ERROR)
        }
    })?;

    // Encode standard base64(name:secret) token payload for API client authentication
    let raw_token = format!("{}:{}", name, secret);
    let encoded_token = BASE64_STANDARD.encode(raw_token.as_bytes());

    Ok(Json(json!({
        "success": true,
        "data": {
            "name": name,
            "token": encoded_token,
            "secret": secret,
            "note": "Save this token now; the plaintext secret cannot be recovered."
        },
        "error": Value::Null
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateKeyRequest {
    pub role: Option<Option<String>>,
    pub rate_limit: Option<i64>,
    pub expires_at: Option<Option<i64>>,
}

/// Updates an existing API key's role, rate limit, or expiration timestamp.
pub async fn update_key(
    Extension(auth): Extension<AuthContext>,
    Path(name): Path<String>,
    Json(payload): Json<UpdateKeyRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "keys.update").await?;

    let role_ref = payload.role.as_ref().map(|opt| opt.as_deref());
    let updated =
        MetadataStore::update_key(&name, role_ref, payload.rate_limit, payload.expires_at)
            .await
            .map_err(|e| AxiomError::new("KEY_UPDATE_FAILED", &e, StatusCode::BAD_REQUEST))?;

    if !updated {
        return Err(AxiomError::new(
            "KEY_NOT_FOUND",
            "API key does not exist",
            StatusCode::NOT_FOUND,
        ));
    }

    Ok(Json(json!({
        "success": true,
        "data": {
            "name": name,
            "status": "updated"
        },
        "error": Value::Null
    })))
}
