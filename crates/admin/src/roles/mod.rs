/*
 * Administrative role management handlers.
 * Owned by: crates/admin
 * Key deps: axum, serde, serde_json, axiom-core, axiom-metadata
 */

use axum::{extract::Path, http::StatusCode, response::IntoResponse, Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use axiom_core::{AuthContext, AxiomError};
use axiom_metadata::models::PermissionRecord;
use axiom_metadata::store::MetadataStore;

use crate::common::validate_clean_name;
use crate::permissions::{check_permission, PermissionPayload};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRoleRequest {
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub permissions: Vec<PermissionPayload>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateRoleRequest {
    pub description: Option<String>,
    pub permissions: Option<Vec<PermissionPayload>>,
}

/// Lists all configured RBAC roles with their attached permission grants directly from the atomic in-memory snapshot.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Returns list of role records and their operations.
///  - Idempotent: Yes.
pub async fn list_roles(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "roles.view").await?;

    let snapshot = axiom_metadata::snapshot::get_snapshot();
    let mut roles: Vec<axiom_metadata::RoleRecord> = snapshot
        .roles
        .values()
        .map(|r| {
            let perms = r
                .permissions
                .iter()
                .map(|p| axiom_metadata::PermissionRecord {
                    id: 0,
                    role_name: r.name.clone(),
                    database: p.database.clone(),
                    table_name: p.table_name.clone(),
                    operations: p.operations.clone(),
                    rls_filter: p.rls_filter.clone(),
                })
                .collect();
            axiom_metadata::RoleRecord {
                name: r.name.clone(),
                description: r.description.clone(),
                created_at: r.created_at,
                permissions: perms,
            }
        })
        .collect();
    roles.sort_by(|a, b| a.name.cmp(&b.name));

    let envelope = json!({
        "success": true,
        "data": {
            "roles": roles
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

/// Creates a new role and defines its initial permission grants.
/// CONTRACT:
///  - Precondition: `payload.name` must be non-empty and alphanumeric/underscores.
///  - Side effects: Writes to SQLite `roles` and `permissions` tables, updates snapshot.
///  - Idempotent: No (fails if role already exists).
pub async fn create_role(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<CreateRoleRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "roles.create").await?;

    let role_name = payload.name.trim();
    validate_clean_name("Role name", role_name)?;

    let permissions: Vec<PermissionRecord> = payload
        .permissions
        .into_iter()
        .map(|p| PermissionRecord {
            id: 0,
            role_name: role_name.to_string(),
            database: p.database,
            table_name: p.table_name,
            operations: p.operations,
            rls_filter: p.rls_filter,
        })
        .collect();

    MetadataStore::create_role(role_name, payload.description.as_deref(), &permissions)
        .await
        .map_err(|e| AxiomError::new("ROLE_CREATION_FAILED", &e, StatusCode::BAD_REQUEST))?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "success": true,
            "data": {
                "name": role_name,
                "message": format!("Role '{}' created successfully", role_name)
            },
            "error": Value::Null
        })),
    ))
}

/// Updates an existing role's description and/or replaces its permission grants.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Side effects: Updates SQLite `roles` and `permissions` tables, updates snapshot.
///  - Idempotent: Yes.
pub async fn update_role(
    Extension(auth): Extension<AuthContext>,
    Path(name): Path<String>,
    Json(payload): Json<UpdateRoleRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "roles.update").await?;

    let permissions = payload.permissions.map(|perms| {
        perms
            .into_iter()
            .map(|p| PermissionRecord {
                id: 0,
                role_name: name.clone(),
                database: p.database,
                table_name: p.table_name,
                operations: p.operations,
                rls_filter: p.rls_filter,
            })
            .collect()
    });

    let updated = MetadataStore::update_role(&name, payload.description.as_deref(), permissions)
        .await
        .map_err(|e| {
            AxiomError::new("ROLE_UPDATE_FAILED", &e, StatusCode::INTERNAL_SERVER_ERROR)
        })?;

    if !updated {
        return Err(AxiomError::new(
            "ROLE_NOT_FOUND",
            "Role does not exist",
            StatusCode::NOT_FOUND,
        ));
    }

    Ok(Json(json!({
        "success": true,
        "data": {
            "message": format!("Role '{}' updated successfully", name)
        },
        "error": Value::Null
    })))
}

/// Deletes a role and its attached permissions.
/// CONTRACT:
///  - Precondition: Verified admin AuthContext.
///  - Side effects: Deletes from SQLite `roles` and `permissions` tables, updates snapshot.
///  - Idempotent: Yes.
pub async fn delete_role(
    Extension(auth): Extension<AuthContext>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "roles.delete").await?;

    let deleted = MetadataStore::delete_role(&name).await.map_err(|e| {
        if e.contains("active API key") {
            AxiomError::new("ROLE_IN_USE", &e, StatusCode::CONFLICT)
        } else {
            AxiomError::new(
                "ROLE_DELETION_FAILED",
                &e,
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
    })?;

    if !deleted {
        return Err(AxiomError::new(
            "ROLE_NOT_FOUND",
            "Role does not exist",
            StatusCode::NOT_FOUND,
        ));
    }

    Ok(Json(json!({
        "success": true,
        "data": {
            "message": format!("Role '{}' deleted successfully", name)
        },
        "error": Value::Null
    })))
}
