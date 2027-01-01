/*
 * Administrative user account management handlers.
 * Owned by: crates/admin
 * Key deps: axum, serde, serde_json, axiom-core, axiom-metadata, axiom-cache
 */

use axum::{extract::Path, http::StatusCode, response::IntoResponse, Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use axiom_core::{AuthContext, AxiomError};
use axiom_metadata::models::UserPermissionSet;
use axiom_metadata::store::MetadataStore;

use crate::permissions::check_permission;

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
