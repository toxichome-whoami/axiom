/*
 * HTTP handlers for blob namespaces: listing, usage, metadata, creation, update, and deletion.
 * Owned by: crates/blob
 */

use super::*;

#[derive(serde::Deserialize)]
pub struct CreateNamespaceRequest {
    pub name: String,
    pub max_bytes: Option<u64>,
    pub is_public: Option<bool>,
    pub cors_origins: Option<Vec<String>>,
    pub versioning: Option<bool>,
}

#[derive(serde::Deserialize)]
pub struct UpdateNamespaceRequest {
    pub new_name: Option<String>,
    pub max_bytes: Option<Option<u64>>,
    pub is_public: Option<bool>,
    pub cors_origins: Option<Vec<String>>,
    pub versioning: Option<bool>,
}

/// Lists storage namespaces with usage metrics. Admin sees all namespaces; API keys see authorized namespaces.
pub async fn list_namespaces_handler(
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    let engine = get_blob_engine()?;
    let namespaces = engine.list_namespaces_info().map_err(map_blob_error)?;

    let can_view_all = auth.role.as_deref() == Some("admin")
        || auth
            .permissions
            .iter()
            .any(|p| p.database == "*" || p.database == "blob:*");

    let filtered = if can_view_all {
        namespaces
    } else {
        namespaces
            .into_iter()
            .filter(|ns| {
                PolicyEngine::evaluate_blob(&auth, &ns.name, "*", "READ").is_ok()
                    || PolicyEngine::evaluate_blob(&auth, &ns.name, "*", "WRITE").is_ok()
            })
            .collect()
    };

    Ok(Json(json!({
        "success": true,
        "data": filtered,
        "error": serde_json::Value::Null
    })))
}

/// Handler returning storage quota, used bytes, space left, and object count for a namespace.
pub async fn get_namespace_usage_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    let can_view_all = auth.role.as_deref() == Some("admin")
        || auth
            .permissions
            .iter()
            .any(|p| p.database == "*" || p.database == "blob:*");
    if !can_view_all {
        PolicyEngine::evaluate_blob(&auth, &namespace, "*", "READ")?;
    }

    let engine = get_blob_engine()?;
    let info = engine
        .get_namespace(&namespace)
        .map_err(map_blob_error)?
        .ok_or_else(|| {
            AxiomError::new(
                "NAMESPACE_NOT_FOUND",
                &format!("Namespace '{}' not found", namespace),
                StatusCode::NOT_FOUND,
            )
        })?;

    let max_bytes = info.max_bytes;
    let used_bytes = info.total_bytes;
    let remaining_bytes = max_bytes.map(|max| max.saturating_sub(used_bytes));
    let percent_used = max_bytes.map(|max| {
        if max > 0 {
            ((used_bytes as f64 / max as f64) * 100.0).min(100.0)
        } else {
            0.0
        }
    });
    let is_quota_exceeded = max_bytes.map(|max| used_bytes >= max).unwrap_or(false);

    Ok(Json(json!({
        "success": true,
        "data": {
            "namespace": info.name,
            "created_at": info.created_at,
            "is_public": info.is_public,
            "max_bytes": max_bytes,
            "used_bytes": used_bytes,
            "remaining_bytes": remaining_bytes,
            "percent_used": percent_used,
            "total_objects": info.total_objects,
            "is_quota_exceeded": is_quota_exceeded,
        },
        "error": serde_json::Value::Null
    })))
}

/// Handler returning detailed metadata for a specific storage namespace.
pub async fn get_namespace_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    let can_view_all = auth.role.as_deref() == Some("admin")
        || auth
            .permissions
            .iter()
            .any(|p| p.database == "*" || p.database == "blob:*");
    if !can_view_all {
        PolicyEngine::evaluate_blob(&auth, &namespace, "*", "READ")?;
    }

    let engine = get_blob_engine()?;
    let info = engine
        .get_namespace(&namespace)
        .map_err(map_blob_error)?
        .ok_or_else(|| {
            AxiomError::new(
                "NAMESPACE_NOT_FOUND",
                &format!("Namespace '{}' not found", namespace),
                StatusCode::NOT_FOUND,
            )
        })?;

    Ok(Json(json!({
        "success": true,
        "data": info,
        "error": serde_json::Value::Null
    })))
}

/// Administrative handler creating a new storage namespace with an optional quota.
pub async fn create_namespace_handler(
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<CreateNamespaceRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "blobs.create").await?;

    let engine = get_blob_engine()?;
    let mut info = engine
        .create_namespace(
            &payload.name,
            payload.max_bytes,
            payload.is_public.unwrap_or(false),
        )
        .map_err(map_blob_error)?;
    if payload.cors_origins.is_some() || payload.versioning.is_some() {
        info = engine
            .update_namespace(
                &payload.name,
                None,
                None,
                None,
                payload.cors_origins,
                payload.versioning,
            )
            .map_err(map_blob_error)?;
    }

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "success": true,
            "data": info,
            "error": serde_json::Value::Null
        })),
    ))
}

/// Administrative handler updating an existing namespace quota, public status, CORS, or renaming it.
pub async fn update_namespace_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
    Json(payload): Json<UpdateNamespaceRequest>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "blobs.update").await?;

    let engine = get_blob_engine()?;
    let info = engine
        .update_namespace(
            &namespace,
            payload.new_name.as_deref(),
            payload.max_bytes,
            payload.is_public,
            payload.cors_origins,
            payload.versioning,
        )
        .map_err(map_blob_error)?;

    Ok(Json(json!({
        "success": true,
        "data": info,
        "error": serde_json::Value::Null
    })))
}

/// Administrative handler permanently deleting a namespace and all stored objects inside it.
pub async fn delete_namespace_handler(
    Path(namespace): Path<String>,
    Extension(auth): Extension<AuthContext>,
) -> Result<impl IntoResponse, AxiomError> {
    check_permission(&auth, "blobs.delete").await?;

    let engine = get_blob_engine()?;
    let deleted_count = engine
        .delete_namespace(&namespace)
        .await
        .map_err(map_blob_error)?;

    Ok(Json(json!({
        "success": true,
        "data": { "deleted_objects": deleted_count },
        "error": serde_json::Value::Null
    })))
}
